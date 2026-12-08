//! Real Claude Code in a guest, with no credentials: a static `ap` builds an
//! agent from Anthropic's release, and runs it in a terminal, as you would.
//! Claude Code runs a tool when the fake upstream, as its model, asks it to.

#![cfg_attr(
    not(target_os = "linux"),
    expect(
        dead_code,
        unused_imports,
        reason = "the tests that use them need Linux"
    )
)]

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use agentfile::Mode;

mod common;
use common::{
    Interactive, MCP_SERVER, Scratch, UPSTREAM_LINES, extensions, listed, pin, plugin, requests,
    run_with_upstream, start_upstream,
};

/// How long Claude Code may take to start in a guest. A start took 38 to 132
/// seconds on a loaded machine in journey step 8.
const STARTS_WITHIN: Duration = Duration::from_secs(600);

/// `screen` without escape sequences and whitespace.
fn visible(screen: &str) -> String {
    let mut text = String::new();
    let mut characters = screen.chars();
    while let Some(character) = characters.next() {
        match character {
            '\x1b' => match characters.next() {
                // An escape sequence ends at the first byte after its
                // intermediate bytes, as in ESC `(` `B`.
                Some(' '..='/') => {
                    for next in characters.by_ref() {
                        if !(' '..='/').contains(&next) {
                            break;
                        }
                    }
                }
                // A control sequence ends at its final byte.
                Some('[') => {
                    for next in characters.by_ref() {
                        if ('\x40'..='\x7e').contains(&next) {
                            break;
                        }
                    }
                }
                // A string ends at BEL, or at ESC `\`.
                Some(']' | 'P' | '_' | '^') => {
                    while let Some(next) = characters.next() {
                        if next == '\x07' {
                            break;
                        }
                        if next == '\x1b' {
                            characters.next();
                            break;
                        }
                    }
                }
                _ => {}
            },
            character if character.is_whitespace() || character.is_control() => {}
            character => text.push(character),
        }
    }
    text
}

// spec(Run): The Claude Code adapter marks `/` as trusted (`projects["/"].hasTrustDialogAccepted` in `~/.claude.json`), so an interactive run whose working directory isn't in a git repository doesn't ask whether to trust it.
#[cfg(target_os = "linux")]
#[test]
fn an_interactive_claude_code_run_reaches_its_prompt_with_no_dialog() {
    let scratch = Scratch::new("dialogs");
    let pin = pin("claude");
    scratch.build(
        "claude",
        &format!(
            "AGENT claude:{}\nOS minimal\nNETWORK -\nMODE auto\n",
            pin.version
        ),
        &pin.lock,
    );
    reaches_its_prompt(Interactive::start(scratch.run("claude")));
}

// Claude Code 2.1.323 counts no trust record above a repository's root, so
// the record for `/` doesn't cover this one.
// spec(Run): Each run also marks its working directory and every directory above it as trusted, so an interactive run whose working directory is in a git repository doesn't ask whether to trust it.
#[cfg(target_os = "linux")]
#[test]
fn an_interactive_claude_code_run_in_a_shared_repository_reaches_its_prompt() {
    let scratch = Scratch::new("repository-dialog");
    let pin = pin("claude");
    scratch.build(
        "claude",
        &format!(
            "AGENT claude:{}\nOS minimal\nNETWORK -\nMODE auto\n",
            pin.version
        ),
        &pin.lock,
    );
    // Claude Code reads the quote and the backslash in its name from the
    // state as JSON.
    let project = scratch.root.join("a \"project\" \\ here");
    repository(&project);
    let mut run = scratch.run("claude");
    run.arg("--share").arg(&project);
    reaches_its_prompt(Interactive::start(run));
}

// Claude Code 2.1.323 looks up its trust records by the path the kernel
// resolves, so the variable covers a link before the guest resolves it.
// spec(Run): The adapter also sets `CLAUDE_CODE_SANDBOXED`, so an interactive run whose working directory goes through a symlink doesn't ask whether to trust it.
#[cfg(target_os = "linux")]
#[test]
fn an_interactive_claude_code_run_whose_working_directory_is_a_symlink_reaches_its_prompt() {
    let scratch = Scratch::new("symlink-dialog");
    linked(&scratch);
    reaches_its_prompt(Interactive::start(scratch.run("linked")));
}

// Claude Code 2.1.323 loads the MCP servers and hooks that a project's agent
// definition declares only when the folder that holds its `.claude` has a
// trust record, and looks the record up by the path the kernel resolves.
// The link is in the share, so only the guest can resolve it. HARNESS.md's
// harness probe: Claude Code connects its servers and starts its session,
// which runs the `SessionStart` hook, before it needs a sign-in.
// spec(Run): Each run also marks the directory its working directory resolves to, and every directory above it, as trusted, so Claude Code loads the MCP servers and hooks that a project's agent definitions in `.claude/agents` declare even when the working directory goes through a symlink.
#[cfg(target_os = "linux")]
#[test]
fn claude_code_loads_a_project_agents_mcp_server_and_hook_through_a_symlink() {
    use std::os::unix::fs::PermissionsExt;
    let scratch = Scratch::new("symlink-agent");
    let app = linked(&scratch);
    fs::create_dir_all(app.join(".claude/agents")).unwrap();
    fs::write(app.join("server.sh"), MCP_SERVER).unwrap();
    fs::set_permissions(app.join("server.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(
        app.join(".claude/agents/hooked.md"),
        "---\nname: hooked\ndescription: Has its own server and hook.\nmcpServers:\n  \
         - inline:\n      type: stdio\n      command: /home/agent/work/repos/app/server.sh\n\
         hooks:\n  SessionStart:\n    - hooks:\n        - type: command\n          \
         command: touch /tmp/hooked\n---\nYou are hooked.\n",
    )
    .unwrap();
    let mut run = Interactive::start(scratch.run("linked"));
    let name = listed(&scratch, &mut run);
    let init = init_event(&scratch, &name, &["--agent", "hooked"]);
    assert!(
        init.contains(r#"{"name":"inline","status":"connected""#),
        "{init}"
    );
    let hooked = scratch.ap(&["exec", &name, "test", "-e", "/tmp/hooked"]);
    assert_eq!(
        hooked.status.code(),
        Some(0),
        "the hook didn't run: {hooked:?}"
    );
}

/// Makes the least that git takes as a repository at `directory`.
fn repository(directory: &Path) {
    for git in [".git/objects", ".git/refs/heads"] {
        fs::create_dir_all(directory.join(git)).unwrap();
    }
    fs::write(directory.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
}

/// Builds the agent `linked`, whose working directory is `~/work/current`,
/// a symlink in its share to the repository `~/work/repos/app`. Returns the
/// repository's host path.
fn linked(scratch: &Scratch) -> PathBuf {
    let pin = pin("claude");
    let work = scratch.root.join("linked/work");
    let app = work.join("repos/app");
    repository(&app);
    std::os::unix::fs::symlink("repos/app", work.join("current")).unwrap();
    scratch.build(
        "linked",
        &format!(
            "AGENT claude:{}\nOS minimal\nNETWORK -\nMODE auto\nSHARE ./work\nWORKDIR ~/work/current\n",
            pin.version
        ),
        &pin.lock,
    );
    app
}

/// The `init` event of Claude Code, run with `arguments` in the run `name`.
/// HARNESS.md's harness probe: Claude Code reports it before it needs a
/// sign-in, and then exits 1, with no credentials.
fn init_event(scratch: &Scratch, name: &str, arguments: &[&str]) -> String {
    let mut args = vec![
        "exec",
        name,
        "/usr/local/bin/claude",
        "-p",
        "Say what you can see.",
        "--output-format",
        "stream-json",
        "--verbose",
    ];
    args.extend(arguments);
    let probe = scratch.ap(&args);
    let shown = String::from_utf8_lossy(&probe.stdout);
    (shown.lines())
        .find(|line| line.contains(r#""subtype":"init""#))
        .unwrap_or_else(|| panic!("no init event: {probe:?}"))
        .to_owned()
}

/// A key in the shape of Anthropic's, which isn't a real one.
const FAKE_KEY: &str = "sk-ant-api03-not-a-real-key-5c0e";

// Claude Code asks whether to use a key from its environment that its state
// doesn't approve. The key isn't a real one, and nothing sends it anywhere
// it could be used.
// spec(AUTH): With Claude Code, the run's `~/.claude.json` approves the placeholder, so an interactive run doesn't ask whether to use the key.
#[cfg(target_os = "linux")]
#[test]
fn an_interactive_run_with_auth_key_doesnt_ask_whether_to_use_it() {
    let scratch = Scratch::new("key-dialog");
    let pin = pin("claude");
    scratch.build(
        "keyed",
        &format!(
            "AGENT claude:{}\nOS minimal\nNETWORK -\nMODE auto\nAUTH key\n",
            pin.version
        ),
        &pin.lock,
    );
    let mut run = scratch.run("keyed");
    run.env("ANTHROPIC_API_KEY", FAKE_KEY);
    reaches_its_prompt(Interactive::start(run));
}

/// Fails unless Claude Code shows its prompt, with no dialog before it.
fn reaches_its_prompt(mut run: Interactive) {
    // The prompt's status line names the mode. Claude Code draws it only
    // once no dialog is in the way.
    run.wait_until("Claude Code's prompt", STARTS_WITHIN, |shown| {
        // Claude Code moves the cursor in place of most spaces.
        let text = visible(shown);
        assert!(
            !text.contains("Itrustthisfolder"),
            "Claude Code asked whether to trust its working directory: {text}"
        );
        assert!(
            !text.contains("DetectedacustomAPIkey"),
            "Claude Code asked whether to use its key: {text}"
        );
        text.contains("⏵⏵automodeon")
    });
}

// spec(SKILL): The adapter writes skills to the harness's skills directory.
// spec(MCP): MCP servers run inside the guest, never on your host.
#[cfg(target_os = "linux")]
#[test]
fn claude_code_lists_the_skill_and_the_mcp_server_it_was_given() {
    let scratch = Scratch::new("extensions");
    let pin = pin("claude");
    let lines = extensions(&scratch, "extended");
    scratch.build(
        "extended",
        &format!(
            "AGENT claude:{}\nOS minimal\nNETWORK -\nMODE auto\n{lines}",
            pin.version
        ),
        &pin.lock,
    );
    let mut run = Interactive::start(scratch.run("extended"));
    let name = listed(&scratch, &mut run);
    let pointer = ap::adapter::claude::mcp_arguments();
    let pointer: Vec<&str> = pointer.iter().map(String::as_str).collect();
    let init = init_event(&scratch, &name, &pointer);
    assert!(init.contains(r#""tidy-notes""#), "{init}");
    // The server ran in the guest, Claude Code connected to it, and it
    // listed its tool.
    assert!(
        init.contains(r#"{"name":"notes","status":"connected""#),
        "{init}"
    );
    assert!(init.contains(r#""mcp__notes__note""#), "{init}");
}

// spec(PLUGIN): `ap` translates it for the harness set by `AGENT`, whatever format the plugin was written in.
// spec(Build): **Translation.** The harness adapter renders `SYSTEM`, `PLUGIN`, `SKILL`, and `MCP` into the harness's own files.
#[cfg(target_os = "linux")]
#[test]
fn claude_code_lists_what_a_plugin_written_for_codex_gives_it() {
    let scratch = Scratch::new("plugin");
    let pin = pin("claude");
    let line = plugin(&scratch, "plugged", "codex");
    scratch.build(
        "plugged",
        &format!(
            "AGENT claude:{}\nOS minimal\nNETWORK -\nMODE auto\n{line}",
            pin.version
        ),
        &pin.lock,
    );
    let mut run = Interactive::start(scratch.run("plugged"));
    let name = listed(&scratch, &mut run);
    let pointer = ap::adapter::claude::plugin_arguments(1);
    let pointer: Vec<&str> = pointer.iter().map(String::as_str).collect();
    let init = init_event(&scratch, &name, &pointer);
    // The plugin's skill is a skill, and a command the user can run.
    assert!(init.contains(r#""tools:tidy-plugin""#), "{init}");
    // The server ran in the guest, in the plugin, and listed its tool.
    assert!(
        init.contains(r#"{"name":"plugin:tools:jot","status":"connected""#),
        "{init}"
    );
    assert!(init.contains("jot__note"), "{init}");
}

// The fake upstream answers as a fake model on Anthropic's Messages API:
// a call of Claude Code's `Bash` tool, and then the message `done`. The real
// Claude Code reads what the fake writes, so this is the fake's oracle.
#[cfg(target_os = "linux")]
#[test]
fn claude_code_runs_a_tool_in_the_guest() {
    let scratch = Scratch::new("claude-tool");
    let upstream = scratch.root.join("upstream");
    let (_upstream, port) = start_upstream(&upstream);
    let pin = pin("claude");
    scratch.build(
        "claude",
        &format!(
            "AGENT claude:{}\nOS minimal\nMODE full\n{UPSTREAM_LINES}",
            pin.version
        ),
        &pin.lock,
    );
    let (_run, name) = run_with_upstream(&scratch, "claude", &upstream);
    let base = format!("ANTHROPIC_BASE_URL=https://host.ap.internal:{port}");
    let key = format!("ANTHROPIC_API_KEY={FAKE_KEY}");
    let mut args = vec!["exec", &name, "env", &base, &key, "/usr/local/bin/claude"];
    args.extend(["-p", "Run the tool.", "--output-format", "stream-json"]);
    args.push("--verbose");
    let arguments = ap::adapter::claude::arguments(pin.version, None, None, Mode::Full);
    args.extend(arguments.iter().map(String::as_str));
    let ran = scratch.ap(&args);
    let shown = format!(
        "{}{}",
        String::from_utf8_lossy(&ran.stdout),
        String::from_utf8_lossy(&ran.stderr)
    );
    assert_eq!(ran.status.code(), Some(0), "{shown}");
    // The run's output ends with the model's message.
    let result = String::from_utf8_lossy(&ran.stdout).lines().last().map(str::to_owned);
    assert!(
        result.is_some_and(|line| line.contains(r#""type":"result""#)
            && line.contains(r#""result":"done""#)),
        "{shown}"
    );
    // The tool ran in the guest, in Claude Code's working directory.
    let wrote = scratch.ap(&["exec", &name, "cat", "tool-ran"]);
    assert_eq!(String::from_utf8_lossy(&wrote.stdout), "the tool ran\n", "{shown}");
    // The fake upstream kept the request that gave the model the tool's
    // result.
    let kept = requests(&upstream);
    let results: Vec<&String> = (kept.iter())
        .filter(|request| request.starts_with("POST /v1/messages"))
        .filter(|request| request.contains(r#""type":"tool_result""#))
        .collect();
    assert_eq!(results.len(), 1, "{shown}{kept:?}");
}

#[test]
fn visible_text_drops_escape_sequences_and_whitespace() {
    let screen = "\x1b[?25l\x1b]0;title\x07⏵⏵ auto\x1b[1Cmode\x1b(B on\r\n\x1b]8;;x\x1b\\on";
    assert_eq!(visible(screen), "⏵⏵automodeonon");
}

#[cfg(target_os = "linux")]
#[test]
fn a_wait_ends_once_the_terminal_shows_what_it_waits_for() {
    let mut command = std::process::Command::new("sh");
    command.args(["-c", "echo ready; exec sleep 60"]);
    let mut run = Interactive::start(command);
    run.wait_until("ready", Duration::from_secs(60), |shown| {
        shown.contains("ready")
    });
}

#[cfg(target_os = "linux")]
#[test]
#[should_panic(expected = "while waiting for nothing")]
fn a_wait_fails_at_once_when_the_run_exits() {
    let mut command = std::process::Command::new("sh");
    command.args(["-c", "exit 3"]);
    let mut run = Interactive::start(command);
    run.wait_until("nothing", Duration::from_secs(600), |_| false);
}

#[cfg(target_os = "linux")]
#[test]
#[should_panic(expected = "waited 0ns for nothing")]
fn a_wait_fails_once_its_time_passes() {
    let mut command = std::process::Command::new("sh");
    command.args(["-c", "exec sleep 60"]);
    let mut run = Interactive::start(command);
    run.wait_until("nothing", Duration::ZERO, |_| false);
}
