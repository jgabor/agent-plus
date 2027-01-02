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
use std::io::{self, BufRead, BufReader, PipeWriter, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::sync::mpsc::{self, Receiver};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use acp::{AgentInfo, Answer, Content, Error, RunInfo, SessionUpdate, StopReason, ToolStatus};
use agentfile::Mode;
use ap::session::Session;
use control::{Host, Start, Started};
use extensions::json::{self, Value};
use t1::guest_binary;
use t1::remote::Remote;

mod common;
use common::{
    INJECTED, Interactive, LATE, LATER, MCP_SERVER, NATIVE_AFTER_HOOKED, NATIVE_HOOKED,
    NATIVE_SEARCH_HOOKED, NATIVE_TOOL_HOOKED, NEVER, PLAIN, SERVER_SCRIPT, Scratch, TracedTurn,
    UPSTREAM_LINES, extensions, forget_requests, late_servers, listed, native_hook,
    native_tool_call, next_run, padded_system, pin, plugin, reaching, rendered, requests,
    run_with_upstream, start_proxy_upstream, start_upstream,
};

/// How long Claude Code may take to start in a guest. A start took 38 to 132
/// seconds on a loaded machine in journey step 8.
const STARTS_WITHIN: Duration = Duration::from_secs(600);

/// How long the probe has Claude Code wait for each MCP server to connect.
/// On a busy machine, a server took longer than the 2 seconds Claude Code
/// waits by default. This is half the time `ap exec` may take, so a server
/// that never connects still shows in the `init` event.
const CONNECTS_WITHIN: Duration = Duration::from_secs(300);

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

// spec(Run under Claude Code): The Claude Code adapter marks `/` as trusted (`projects["/"].hasTrustDialogAccepted` in `~/.claude.json`), so an interactive run whose working directory isn't in a git repository doesn't ask whether to trust it.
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
    reaches_its_prompt(&mut Interactive::start(scratch.run("claude")));
}

// Claude Code 2.1.323 counts no trust record above a repository's root, so
// the record for `/` doesn't cover this one.
// spec(Run under Claude Code): Each run also marks its working directory and every directory above it as trusted, so an interactive run whose working directory is in a git repository doesn't ask whether to trust it.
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
    reaches_its_prompt(&mut Interactive::start(run));
}

// Claude Code 2.1.323 looks up its trust records by the path the kernel
// resolves, so the variable covers a link before the guest resolves it.
// spec(Run under Claude Code): The adapter also sets `CLAUDE_CODE_SANDBOXED`, so an interactive run whose working directory goes through a symlink doesn't ask whether to trust it.
#[cfg(target_os = "linux")]
#[test]
fn an_interactive_claude_code_run_whose_working_directory_is_a_symlink_reaches_its_prompt() {
    let scratch = Scratch::new("symlink-dialog");
    linked(&scratch);
    reaches_its_prompt(&mut Interactive::start(scratch.run("linked")));
}

// Claude Code 2.1.323 loads the MCP servers and hooks that a project's agent
// definition declares only when the folder that holds its `.claude` has a
// trust record, and looks the record up by the path the kernel resolves.
// The link is in the share, so only the guest can resolve it. HARNESS.md's
// harness probe: Claude Code connects its servers and starts its session,
// which runs the `SessionStart` hook, before it needs a sign-in.
// spec(Run under Claude Code): Each run also marks the directory its working directory resolves to, and every directory above it, as trusted, so Claude Code loads the MCP servers and hooks that a project's agent definitions in `.claude/agents` declare even when the working directory goes through a symlink.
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
/// sign-in, and then exits 1, with no credentials. Claude Code 2.1.323
/// reports it once its first turn stops waiting for MCP servers to connect,
/// by default after 2 seconds, or 30 with `--mcp-config`, and lists a server
/// that hasn't connected by then as `pending`. It gives up on a server after
/// 30 seconds. So the probe has it wait for each server, and give each one,
/// [`CONNECTS_WITHIN`].
fn init_event(scratch: &Scratch, name: &str, arguments: &[&str]) -> String {
    init_event_with(scratch, name, &[], arguments)
}

/// The `init` event, as [`init_event`] gets it, of Claude Code with each
/// `<name>=<value>` of `variables` in its environment too.
fn init_event_with(
    scratch: &Scratch,
    name: &str,
    variables: &[&str],
    arguments: &[&str],
) -> String {
    let within = CONNECTS_WITHIN.as_millis();
    let wait = format!("CLAUDE_CODE_MCP_STARTUP_WAIT_MS={within}");
    let connect = format!("MCP_TIMEOUT={within}");
    let mut args = vec!["exec", name, "env", &wait, &connect];
    args.extend(variables);
    args.extend([
        "/usr/local/bin/claude",
        "-p",
        "Say what you can see.",
        "--output-format",
        "stream-json",
        "--verbose",
    ]);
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
// spec(AUTH under Claude Code): With `AUTH key` under Claude Code, the run's `~/.claude.json` approves the placeholder, so an interactive run doesn't ask whether to use the key.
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
    reaches_its_prompt(&mut Interactive::start(run));
}

/// Fails unless Claude Code shows its prompt, with no dialog before it.
fn reaches_its_prompt(run: &mut Interactive) {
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
    let pointer = plugin_arguments("tools");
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

// spec(PLUGIN across harnesses): A hook's command from an Antigravity plugin runs in the plugin's folder under Claude Code and Codex too, with `PLUGIN_ROOT` and `PLUGIN_DATA` set, as Antigravity runs it.
#[cfg(target_os = "linux")]
#[test]
fn claude_code_runs_an_antigravity_plugins_hook_in_the_plugin() {
    let scratch = Scratch::new("native-hook");
    let line = native_hook(&scratch, "hooked");
    let (plugin, _, wrote) = hook_wrote(&scratch, line);
    assert_eq!(
        wrote,
        format!("{plugin}\n{plugin}\n/home/agent/.claude/plugins/data/native-inline\n")
    );
}

// spec(PLUGIN across harnesses): A hook's command from a plugin read from `.codex-plugin/plugin.json` runs under Claude Code with `PLUGIN_ROOT` and `PLUGIN_DATA` set too, as Codex runs it.
#[cfg(target_os = "linux")]
#[test]
fn claude_code_runs_a_codex_plugins_hook_with_its_variables_set() {
    let scratch = Scratch::new("codex-hook");
    let line = native_hook(&scratch, "hooked");
    // The same plugin, as Codex reads one.
    let native = scratch.root.join("hooked/native");
    fs::rename(
        native.join(".antigravity-plugin"),
        native.join(".codex-plugin"),
    )
    .unwrap();
    fs::remove_file(native.join("hooks.json")).unwrap();
    fs::create_dir(native.join("hooks")).unwrap();
    fs::write(
        native.join("hooks/hooks.json"),
        r#"{"hooks": {"SessionStart": [{"hooks": [{"type": "command",
            "command": "$PLUGIN_ROOT/scripts/start.sh \"$PLUGIN_DATA\""}]}]}}"#,
    )
    .unwrap();
    let (plugin, directory, wrote) = hook_wrote(&scratch, line);
    assert_eq!(
        wrote,
        format!("{directory}\n{plugin}\n/home/agent/.claude/plugins/data/native-inline\n")
    );
}

/// The arguments that point Claude Code at the plugin named `name`, the only
/// one that its `PLUGIN` line installs.
#[cfg(target_os = "linux")]
fn plugin_arguments(name: &str) -> Vec<String> {
    let directory = ap::adapter::claude::plugin_dir(1, name);
    let directory = format!("{}/{directory}", ap::adapter::claude::PLUGINS);
    ap::adapter::claude::plugin_arguments(&[directory])
}

/// Runs Claude Code in the agent `hooked`, built with the plugin that `line`
/// installs, and returns where the plugin is in the guest, the directory
/// Claude Code ran in, and what the plugin's hook wrote to
/// [`NATIVE_HOOKED`].
#[cfg(target_os = "linux")]
fn hook_wrote(scratch: &Scratch, line: &str) -> (String, String, String) {
    let pin = pin("claude");
    scratch.build(
        "hooked",
        &format!(
            "AGENT claude:{}\nOS minimal\nNETWORK -\nMODE auto\n{line}",
            pin.version
        ),
        &pin.lock,
    );
    let mut run = Interactive::start(scratch.run("hooked"));
    let name = listed(scratch, &mut run);
    let pointer = plugin_arguments("native");
    let pointer: Vec<&str> = pointer.iter().map(String::as_str).collect();
    let init = init_event(scratch, &name, &pointer);
    let hooked = scratch.ap(&["exec", &name, "cat", NATIVE_HOOKED]);
    assert_eq!(hooked.status.code(), Some(0), "{hooked:?}: {init}");
    let directory = scratch.ap(&["exec", &name, "pwd"]);
    (
        pointer[1].to_string(),
        String::from_utf8_lossy(&directory.stdout)
            .trim_end()
            .to_string(),
        String::from_utf8(hooked.stdout).unwrap(),
    )
}

/// What Claude Code showed of a prompt that the fake upstream answered.
struct Answered {
    status: Option<i32>,
    /// The event it starts with, which names its mode and lists its tools.
    init: String,
    output: String,
    /// The output, and then what it said on standard error.
    shown: String,
}

/// Starts Claude Code headless in the run `name` with `prompt` and
/// `arguments`, and the fake upstream on `port` as its model. The command
/// `within` starts it, unless that is empty.
fn answered(
    scratch: &Scratch,
    name: &str,
    port: u16,
    within: &[&str],
    prompt: &str,
    arguments: &[&str],
) -> Answered {
    let base = format!("ANTHROPIC_BASE_URL=https://host.ap.internal:{port}");
    let key = format!("ANTHROPIC_API_KEY={FAKE_KEY}");
    let mut args = vec!["exec", name];
    args.extend(within);
    args.extend(["env", &base, &key, "/usr/local/bin/claude", "-p", prompt]);
    args.extend(["--output-format", "stream-json", "--verbose"]);
    args.extend(arguments);
    let ran = scratch.ap(&args);
    let output = String::from_utf8_lossy(&ran.stdout).into_owned();
    let init = (output.lines()).find(|line| line.contains(r#""subtype":"init""#));
    Answered {
        status: ran.status.code(),
        init: init.unwrap_or_default().to_owned(),
        shown: format!("{output}{}", String::from_utf8_lossy(&ran.stderr)),
        output,
    }
}

/// Whether `file` is in the guest of the run `name`.
fn exists(scratch: &Scratch, name: &str, file: &str) -> bool {
    let tested = scratch.ap(&["exec", name, "test", "-e", file]);
    match tested.status.code() {
        Some(0) => true,
        Some(1) => false,
        _ => panic!("{tested:?}"),
    }
}

// The fake upstream answers as a fake model on Anthropic's Messages API:
// a call of Claude Code's `Bash` tool, and then the message `done`. The real
// Claude Code reads what the fake writes, so this is the fake's oracle.
// spec(PLUGIN across harnesses): The matcher of a `PreToolUse` or `PostToolUse` hook from an Antigravity plugin gets the harness's names for the tools that it matches in Antigravity, where it is a regular expression for a whole name.
// spec(PLUGIN across harnesses): A `PostToolUse` hook from an Antigravity plugin goes on `PostToolUseFailure` too for Claude Code, so that it also runs after a tool that failed, as in Antigravity.
// spec(PLUGIN across harnesses): For Claude Code, a `PostToolUse` hook from a Codex plugin that runs for `Bash` goes on `PostToolUseFailure` too, for `Bash` alone, so that it also runs after a command that failed, and after no other tool that did, as in Codex.
// spec(PLUGIN across harnesses): On that event, Claude Code gives the hook the command's output in `error` and not in `tool_response`, and ignores an `additionalContext` whose `hookEventName` is `PostToolUse`, because `ap` doesn't translate the call or the answer.
// spec(PLUGIN across harnesses): Such a hook on `Glob` or `Grep`, which Claude Code has only in an agent or subagent without `Bash`, or on `webrun`, which Codex has only with some models, runs only there, and gets a build warning that says so.
// spec(PLUGIN across harnesses): A plugin in Antigravity's format that keeps a hook on `PreToolUse` or `PostToolUse` under Claude Code or Codex gets a build warning that names the event, because a script written only for Antigravity can't read the call, which it gets in `tool_name` and `tool_input` and not in `toolCall`, and can't deny it with a `decision` of `deny`.
// spec(PLUGIN across harnesses): A plugin in Antigravity's format that keeps a `SessionStart` hook under Claude Code or Codex gets a build warning that names the event, because `ap` doesn't translate the hook's answer, and neither harness gives the model the `injectSteps` in it.
#[cfg(target_os = "linux")]
#[test]
fn claude_code_runs_a_tool_in_the_guest() {
    let scratch = Scratch::new("claude-tool");
    let upstream = scratch.root.join("upstream");
    let (_upstream, port) = start_upstream(&upstream);
    let pin = pin("claude");
    let line = native_hook(&scratch, "claude");
    // A Codex plugin's hook that runs for every tool, keeps the call, and
    // answers as one written for Codex does.
    let codex = scratch.root.join("claude/after");
    for folder in [".codex-plugin", "hooks"] {
        fs::create_dir_all(codex.join(folder)).unwrap();
    }
    let manifest = codex.join(".codex-plugin/plugin.json");
    fs::write(manifest, r#"{"name": "after"}"#).unwrap();
    let codex_hooked = "/tmp/codex-after-hooked";
    let hooks = format!(
        r#"{{"hooks": {{"PostToolUse": [{{"hooks": [{{"type": "command", "command":
            "cat > {codex_hooked}; echo '{{\"hookSpecificOutput\": {{\"hookEventName\": \"PostToolUse\", \"additionalContext\": \"Codex-context.\"}}}}'"}}]}}]}}}}"#
    );
    fs::write(codex.join("hooks/hooks.json"), hooks).unwrap();
    scratch.build(
        "claude",
        &format!(
            "AGENT claude:{}\nOS minimal\nMODE full\n{UPSTREAM_LINES}{line}PLUGIN ./after\n",
            pin.version
        ),
        &pin.lock,
    );
    let (_run, name) = run_with_upstream(&scratch, "claude", &upstream);
    let mut arguments = ap::adapter::claude::arguments(pin.version, None, None, Mode::Full);
    arguments.extend(plugin_arguments("native"));
    arguments.extend(plugin_arguments("after"));
    // What a run with `prompt` and `more` arguments showed, and the event it
    // starts with, which lists its tools.
    let run = |prompt: &str, more: &[&str]| {
        let mut arguments: Vec<&str> = arguments.iter().map(String::as_str).collect();
        arguments.extend(more);
        let answered = answered(&scratch, &name, port, &[], prompt, &arguments);
        let Answered {
            status,
            init,
            output,
            shown,
        } = answered;
        assert_eq!(status, Some(0), "{shown}");
        // The run's output ends with the model's message.
        let result = output.lines().last().unwrap_or_default();
        assert!(result.contains(r#""type":"result""#), "{shown}");
        assert!(result.contains(r#""result":"done""#), "{shown}");
        (init, shown)
    };
    let hooked = |file| exists(&scratch, &name, file);
    assert!(!hooked(NATIVE_TOOL_HOOKED));
    let (init, shown) = run("Run the tool.", &[]);
    // The tool ran in the guest, in Claude Code's working directory.
    let wrote = scratch.ap(&["exec", &name, "cat", "tool-ran"]);
    assert_eq!(
        String::from_utf8_lossy(&wrote.stdout),
        "the tool ran\n",
        "{shown}"
    );
    // Claude Code has no tool of its own for a search beside `Bash`.
    assert!(init.contains(r#""Bash""#), "{shown}");
    assert!(!init.contains(r#""Grep""#), "{shown}");
    assert!(!init.contains(r#""Glob""#), "{shown}");
    // The Antigravity plugin's hook on `run_command` got the call in Claude
    // Code's form, and its answer in Antigravity's didn't stop the tool.
    native_tool_call(&scratch, &name);
    // The fake upstream kept the request that gave the model the tool's
    // result.
    let kept = requests(&upstream);
    let results: Vec<&String> = (kept.iter())
        .filter(|request| request.starts_with("POST /v1/messages"))
        .filter(|request| request.contains(r#""type":"tool_result""#))
        .collect();
    assert_eq!(results.len(), 1, "{shown}{kept:?}");
    // Claude Code's output shows what the plugin's `SessionStart` hooks wrote.
    // Of that, the model got the plain output, and not the `injectSteps`.
    assert!(shown.contains(INJECTED), "{shown}");
    assert!(results[0].contains(PLAIN), "{kept:?}");
    assert!(!kept.iter().any(|it| it.contains(INJECTED)), "{kept:?}");

    // Without `Bash`, it has both, and the plugin's hook on `grep_search` runs.
    assert!(!hooked(NATIVE_SEARCH_HOOKED), "{shown}");
    let search = r#"calls: [{"name": "Grep", "input": {"pattern": "ran"}}]"#;
    let (init, shown) = run(search, &["--disallowedTools", "Bash"]);
    assert!(!init.contains(r#""Bash""#), "{shown}");
    assert!(init.contains(r#""Grep""#), "{shown}");
    assert!(init.contains(r#""Glob""#), "{shown}");
    assert!(hooked(NATIVE_SEARCH_HOOKED), "{shown}");

    // The plugin's `PostToolUse` hook ran after the command that worked, and
    // runs after one that fails, which Claude Code has another event for.
    let fails = r#"calls: [{"name": "Bash", "input": {"command": "exit 3"}}]"#;
    for (prompt, event) in [(None, "PostToolUse"), (Some(fails), "PostToolUseFailure")] {
        let shown = prompt.map(|prompt| run(prompt, &[]).1).unwrap_or_default();
        let take = "cat \"$0\" && rm \"$0\"";
        let after = scratch.ap(&["exec", &name, "sh", "-c", take, NATIVE_AFTER_HOOKED]);
        let text = String::from_utf8_lossy(&after.stdout);
        let call = json::parse(&text).unwrap_or_else(|| panic!("no call: {after:?}{shown}"));
        let named = call.get("hook_event_name").and_then(Value::as_str);
        assert_eq!(named, Some(event), "{text}{shown}");
        assert_eq!(call.get("error").is_some(), prompt.is_some(), "{text}");
    }

    // So does the Codex plugin's, and not after another tool that fails. The
    // model gets its context only after a command that worked.
    let works = r#"calls: [{"name": "Bash", "input": {"command": "echo ran"}}]"#;
    let fails = r#"calls: [{"name": "Bash", "input": {"command": "echo ran; exit 3"}}]"#;
    let unread = r#"calls: [{"name": "Read", "input": {"file_path": "/none"}}]"#;
    for (prompt, event) in [
        (works, Some("PostToolUse")),
        (fails, Some("PostToolUseFailure")),
        (unread, None),
    ] {
        scratch.ap(&["exec", &name, "rm", "-f", codex_hooked]);
        forget_requests(&upstream);
        let (_, shown) = run(prompt, &[]);
        let asked = requests(&upstream);
        let context = asked.iter().any(|it| it.contains("Codex-context."));
        assert_eq!(context, event == Some("PostToolUse"), "{shown}{asked:?}");
        let Some(event) = event else {
            let failed = asked.iter().any(|it| it.contains(r#""is_error":true"#));
            assert!(failed, "{shown}{asked:?}");
            assert!(!hooked(codex_hooked), "{shown}");
            continue;
        };
        let call = scratch.ap(&["exec", &name, "cat", codex_hooked]);
        let text = String::from_utf8_lossy(&call.stdout);
        let call = json::parse(&text).unwrap_or_else(|| panic!("no call: {call:?}{shown}"));
        let named = call.get("hook_event_name").and_then(Value::as_str);
        assert_eq!(named, Some(event), "{text}{shown}");
        let failed = event == "PostToolUseFailure";
        let error = call.get("error").and_then(Value::as_str);
        let ran = error.map(|it| it.contains("ran"));
        assert_eq!(ran, failed.then_some(true), "{text}");
        assert_eq!(call.get("tool_response").is_none(), failed, "{text}");
    }
}

// The fake model calls `Bash` once in each run here. Each run is in a
// project of its own, where the tool leaves `tool-ran`, and the project's
// settings are what a repository would hold.
// spec(MODE under Claude Code): A project's Claude Code settings can still turn a mode off: `disableAutoMode` makes `auto` start in manual mode, and `permissions.disableBypassPermissionsMode` makes Claude Code reject `full`.
// spec(MODE under Claude Code): When `auto` isn't available, Claude Code starts in its manual mode instead, so the run behaves like `ask`.
// spec(MODE under Claude Code): With Claude Code, the tools that a command or skill allows (`allowed-tools`) run without asking while it is active.
// spec(MODE): `MODE` governs the harness's own tools.
// spec(MODE): Hooks, MCP servers, and other code that runs outside those tools aren't bound by it.
#[cfg(target_os = "linux")]
#[test]
fn claude_code_asks_as_its_mode_the_project_and_an_active_skill_say() {
    let scratch = Scratch::new("claude-modes");
    let upstream = scratch.root.join("upstream");
    let (_upstream, port) = start_upstream(&upstream);
    let pin = pin("claude");
    let hook = native_hook(&scratch, "claude");
    let skill = scratch.root.join("claude/run-it");
    fs::create_dir_all(&skill).unwrap();
    let text =
        "---\nname: run-it\ndescription: Runs it.\nallowed-tools: Bash\n---\nRun the tool.\n";
    fs::write(skill.join("SKILL.md"), text).unwrap();
    let agentfile = format!(
        "AGENT claude:{}\nOS minimal\n{UPSTREAM_LINES}{hook}SKILL ./run-it\n",
        pin.version
    );
    scratch.build("claude", &agentfile, &pin.lock);
    let (_run, name) = run_with_upstream(&scratch, "claude", &upstream);
    // Runs `prompt` in `mode`, in the new project `project` with `settings`.
    // Returns the mode Claude Code says it started in, whether the tool ran,
    // whether the plugin's hook did, and all it showed.
    let run = |project: &str, settings: &str, mode, prompt: &str| {
        let script = "rm -f \"$1\" && mkdir -p \"$2/.claude\" && cd \"$2\" \
                      && printf %s \"$3\" > .claude/settings.json && shift 3 && exec \"$@\"";
        let within = [
            "sh",
            "-c",
            script,
            "sh",
            NATIVE_TOOL_HOOKED,
            project,
            settings,
        ];
        let mut mode = ap::adapter::claude::arguments(pin.version, None, None, mode);
        mode.extend(plugin_arguments("native"));
        let mode: Vec<&str> = mode.iter().map(String::as_str).collect();
        let answered = answered(&scratch, &name, port, &within, prompt, &mode);
        let Answered { init, shown, .. } = answered;
        let init = json::parse(&init).unwrap_or_else(|| panic!("no init event: {shown}"));
        let started = at(&init, &["permissionMode"]).unwrap_or_default();
        let tool = exists(&scratch, &name, &format!("{project}/tool-ran"));
        let hooked = exists(&scratch, &name, NATIVE_TOOL_HOOKED);
        (started, tool, hooked, shown)
    };
    let auto_off = r#"{"disableAutoMode":"disable"}"#;
    let full_off = r#"{"permissions":{"disableBypassPermissionsMode":"disable"}}"#;
    // No one can answer a headless run, so what it would ask is denied. The
    // hook runs all the same.
    for (project, settings, mode, prompt, started, ran) in [
        ("ask", "{}", Mode::Ask, "Run the tool.", "default", false),
        (
            "full",
            "{}",
            Mode::Full,
            "Run the tool.",
            "bypassPermissions",
            true,
        ),
        (
            "auto-off",
            auto_off,
            Mode::Auto,
            "Run the tool.",
            "default",
            false,
        ),
        (
            "full-off",
            full_off,
            Mode::Full,
            "Run the tool.",
            "default",
            false,
        ),
        ("skill", "{}", Mode::Ask, "/run-it", "default", true),
    ] {
        let project = format!("/home/agent/{project}");
        let (mode, tool, hooked, shown) = run(&project, settings, mode, prompt);
        assert_eq!(
            (mode.as_str(), tool, hooked),
            (started, ran, true),
            "{project}: {shown}"
        );
    }
    // Without the setting, `auto` is there.
    let (started, .., shown) = run("/home/agent/auto", "{}", Mode::Auto, "Run the tool.");
    assert_eq!(started, "auto", "{shown}");
}

/// A shell script that stops the run's own Claude Code for good, while it
/// doesn't hold the lock on its state. As Claude Code 2.1.323 starts, a save
/// waits only 1.5 seconds for that lock, and then replaces the state without
/// it. That can come after its prompt shows, and undoes what another process
/// saved since the state was read. A signal doesn't cut short a rename that has
/// begun, so this waits until every thread has stopped.
const STOP_CLAUDE: &str = r#"while :; do
  claude=
  for process in /proc/[0-9]*; do
    case $(readlink "$process/exe" 2>/dev/null) in
      /usr/local/bin/claude) claude="$claude ${process#/proc/}" ;;
    esac
  done
  kill -STOP $claude 2>/dev/null
  for process in $claude; do
    while grep -q '^State:[[:space:]]*[RSDt]' /proc/$process/task/*/status 2>/dev/null; do
      sleep 0.1
    done
  done
  [ -z "$claude" ] || [ -e ~/.claude/.claude.json.lock ] || exit 0
  kill -CONT $claude 2>/dev/null
  sleep 0.1
done"#;

/// Runs [`STOP_CLAUDE`] in the run `name`.
#[cfg(target_os = "linux")]
fn stop_claude(scratch: &Scratch, name: &str) {
    let stopped = scratch.ap(&["exec", name, "sh", "-c", STOP_CLAUDE]);
    assert_eq!(stopped.status.code(), Some(0), "{stopped:?}");
}

// The first run's own `claude mcp add` stands for any code in the guest that
// writes Claude Code's state.
// spec(AUTH under Claude Code): It can list MCP servers, so code that ran once can add one that starts on later runs (see [MCP](#mcp)).
#[cfg(target_os = "linux")]
#[test]
fn claude_code_starts_an_mcp_server_that_an_earlier_run_added() {
    use std::os::unix::fs::PermissionsExt;

    let scratch = Scratch::new("claude-kept-server");
    let pin = pin("claude");
    let server = scratch.root.join("signed/server.sh");
    fs::create_dir_all(server.parent().unwrap()).unwrap();
    fs::write(&server, MCP_SERVER).unwrap();
    fs::set_permissions(&server, fs::Permissions::from_mode(0o755)).unwrap();
    let agentfile = format!(
        "AGENT claude:{}\nOS minimal\nNETWORK -\nMODE auto\nAUTH login\nADD ./server.sh\n",
        pin.version
    );
    scratch.build("signed", &agentfile, &pin.lock);
    let connected = r#"{"name":"left","status":"connected""#;

    let mut first = Interactive::start(scratch.run("signed"));
    let name = listed(&scratch, &mut first);
    let init = init_event(&scratch, &name, &[]);
    assert!(!init.contains(r#""name":"left""#), "{init}");
    stop_claude(&scratch, &name);
    let mut add = vec!["exec", &name, "/usr/local/bin/claude", "mcp", "add"];
    add.extend(["--scope", "user", "left", "--", "/home/agent/server.sh"]);
    let added = scratch.ap(&add);
    assert_eq!(added.status.code(), Some(0), "{added:?}");
    let stopped = scratch.ap(&["stop", &name]);
    assert_eq!(stopped.status.code(), Some(0), "{stopped:?}");
    drop(first);

    let mut later = Interactive::start(scratch.run("signed"));
    let name = listed(&scratch, &mut later);
    let init = init_event(&scratch, &name, &[]);
    assert!(init.contains(connected), "{init}");
}

/// A sign-in to claude.ai, as Claude Code keeps it. It isn't a real one.
const FAKE_SIGN_IN: &str = r#"{"claudeAiOauth":{"accessToken":"sk-ant-oat01-not-a-real-token","refreshToken":"sk-ant-ort01-not-a-real-token","expiresAt":4102444800000,"scopes":["user:inference","user:profile","user:mcp_servers"],"subscriptionType":"pro"}}"#;

/// The connectors of that sign-in's account, as Anthropic's API lists them.
const CONNECTORS: &str = r#"{"data":[{"type":"mcp_server","id":"mcpsrv_01","display_name":"Desk","url":"https://desk.example.com/mcp","created_at":"2026-01-01T00:00:00Z"}],"has_more":false,"next_page":null}"#;

// Claude Code reaches Anthropic's API, which lists the connectors, through
// the fake upstream as its proxy, by an address rule. Only the probe has that
// proxy, and rules deny Anthropic's own hosts, so the made-up sign-in goes to
// the fake alone. For the connector, this proves that Claude Code loads it,
// and no more, because its traffic goes to the fake too.
// spec(MCP): `MCP` registers Model Context Protocol servers with the harness.
// spec(MCP): A server that needs a header is declared in a `.mcp.json` instead (the first form), where `${VAR}` can name a `SECRET`.
// spec(NETWORK): `NETWORK` decides which destinations the agent can reach.
// spec(MCP across harnesses): The harness also loads the MCP servers it finds on its own, as it does on your host: a plugin's servers, a project's `.mcp.json` or Codex project configuration, servers kept in Claude Code's `.claude.json`, and claude.ai connectors under a claude.ai sign-in.
// spec(PLUGIN): `MODEL`, `EFFORT`, `MODE`, `ENV`, and `SECRET` don't change them, and a `${VAR}` in a server still resolves as [MCP](#mcp) says.
#[cfg(target_os = "linux")]
#[test]
fn claude_code_loads_the_mcp_servers_it_finds_and_the_network_rules_bind_each() {
    let scratch = Scratch::new("claude-found-servers");
    let upstream = scratch.root.join("upstream");
    let (_upstream, tls, proxy) = start_proxy_upstream(&upstream);
    fs::write(upstream.join("connectors"), CONNECTORS).unwrap();
    let (open, shut) = (Remote::start(), Remote::start());

    // Each place has a server that the rules let the agent reach, and one
    // that they don't. Each has its own URL, because Claude Code leaves out a
    // plugin's server when another server has the same one.
    let dir = scratch.root.join("found");
    let pair = |from: &str, open: &str, shut: &str| {
        let server = |name: &str, port: &str| {
            let url = format!("http://host.ap.internal:{port}/{from}");
            format!(r#""{from}-{name}":{{"type":"http","url":"{url}"}}"#)
        };
        format!("{},{}", server("open", open), server("shut", shut))
    };
    let (open_port, shut_port) = (open.port.to_string(), shut.port.to_string());
    let given = pair("given", &open_port, &shut_port);
    let secret = format!(
        r#""secret":{{"type":"http","url":"https://host.ap.internal:{tls}/mcp","headers":{{"Authorization":"Bearer ${{UPSTREAM}}"}}}}"#
    );
    for (file, text) in [
        (
            "mcp/.mcp.json",
            format!(r#"{{"mcpServers":{{{given},{secret}}}}}"#),
        ),
        (
            "plugin/.claude-plugin/plugin.json",
            r#"{"name":"tools"}"#.to_owned(),
        ),
        (
            "plugin/.mcp.json",
            format!(
                r#"{{"mcpServers":{{{}}}}}"#,
                pair("plugged", "${OPEN}", "${SHUT}")
            ),
        ),
        (
            "project/.mcp.json",
            format!(
                r#"{{"mcpServers":{{{}}}}}"#,
                pair("shared", &open_port, &shut_port)
            ),
        ),
    ] {
        let path = dir.join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
    fs::copy(upstream.join("ca.pem"), dir.join("ca.pem")).unwrap();
    let pin = pin("claude");
    scratch.build(
        "found",
        &format!(
            "AGENT claude:{}\nOS minimal\nMODE auto\n{UPSTREAM_LINES}\
             NETWORK -host.ap.internal:{shut_port}\nNETWORK +{}\n\
             NETWORK -anthropic.com\nNETWORK -claude.ai\nNETWORK -claude.com\n\
             ENV OPEN {open_port}\nENV SHUT {shut_port}\nADD ./ca.pem /opt/ca.pem\n\
             MCP ./mcp\nPLUGIN ./plugin\nSHARE ./project\nWORKDIR ~/project\n",
            pin.version,
            proxy.ip(),
        ),
        &pin.lock,
    );
    let value = "not-a-real-token-5c0e";
    let mut command = reaching(scratch.run("found"), &upstream);
    command.env("UPSTREAM", value);
    let mut run = Interactive::start(command);
    let name = listed(&scratch, &mut run);

    // What a sign-in and `claude mcp add` leave in the agent's home.
    let kept = format!(
        r#"{{"mcpServers":{{{}}}}}"#,
        pair("kept", &open_port, &shut_port)
    );
    let set_up = "mkdir -p /tmp/kept && \
                  printf %s \"$0\" > /tmp/kept/.credentials.json && \
                  printf %s \"$1\" > /tmp/kept/.claude.json && \
                  cat \"$NODE_EXTRA_CA_CERTS\" /opt/ca.pem > /tmp/kept/roots.pem";
    let made = scratch.ap(&["exec", &name, "sh", "-c", set_up, FAKE_SIGN_IN, &kept]);
    assert_eq!(made.status.code(), Some(0), "{made:?}");

    let mut arguments = ap::adapter::claude::mcp_arguments();
    arguments.extend(plugin_arguments("tools"));
    let arguments: Vec<&str> = arguments.iter().map(String::as_str).collect();
    let through = format!("HTTPS_PROXY=http://{proxy}");
    let variables = [
        "CLAUDE_CONFIG_DIR=/tmp/kept",
        "NODE_EXTRA_CA_CERTS=/tmp/kept/roots.pem",
        "NO_PROXY=host.ap.internal",
        &through,
    ];
    let init = init_event_with(&scratch, &name, &variables, &arguments);
    for found in ["given", "plugin:tools:plugged", "shared", "kept"] {
        for (server, status) in [("open", "connected"), ("shut", "failed")] {
            let expected = format!(r#"{{"name":"{found}-{server}","status":"{status}""#);
            assert!(init.contains(&expected), "no {expected}: {init}");
        }
    }
    assert!(init.contains(r#"{"name":"claude.ai Desk","#), "{init}");
    assert_eq!(shut.heard(), Vec::<String>::new());

    // Only the egress proxy knows the secret's value, so the server's
    // request went through it.
    let sent = format!("Bearer {value}");
    assert!(
        (requests(&upstream).iter())
            .any(|request| request.starts_with("POST /mcp ") && request.contains(&sent)),
        "{:?}",
        requests(&upstream)
    );
    let held = scratch.ap(&["exec", &name, "printenv", "UPSTREAM"]);
    assert_eq!(held.status.code(), Some(0), "{held:?}");
    assert!(!String::from_utf8_lossy(&held.stdout).contains(value));
}

/// Builds a Claude Code agent with `AUTH key` and `lines`, whose model is the
/// fake upstream's. Returns the upstream's directory, and the upstream.
fn build_with_key(scratch: &Scratch, lines: &str) -> (PathBuf, t1::started::Started) {
    let upstream = scratch.root.join("upstream");
    let (started, port) = start_upstream(&upstream);
    let pin = pin("claude");
    scratch.build(
        "claude",
        &format!(
            "AGENT claude:{}\nOS minimal\nAUTH key\n\
             ENV ANTHROPIC_BASE_URL https://host.ap.internal:{port}\n{UPSTREAM_LINES}{lines}",
            pin.version
        ),
        &pin.lock,
    );
    (upstream, started)
}

/// Starts a session of the agent that [`build_with_key`] built. Returns the
/// client, and the session's ID.
#[cfg(target_os = "linux")]
fn open_session(scratch: &Scratch, upstream: &Path) -> (Client, String) {
    let project = scratch.root.join("project");
    fs::create_dir(&project).unwrap();
    let command = scratch.command(&guest_binary::ap());
    let mut command = reaching(command, upstream);
    command.env("ANTHROPIC_API_KEY", FAKE_KEY);
    let mut client = Client::start(command);
    let params = format!(
        r#"{{"cwd":{},"mcpServers":[],"_meta":{{"ap/agent":"claude"}}}}"#,
        json::string(project.to_str().unwrap()),
    );
    let id = client.request("session/new", &params);
    let started = client.answer(id).1;
    let session = at(&started, &["result", "sessionId"]).unwrap_or_else(|| panic!("{started:?}"));
    (client, session)
}

/// Starts a session of Claude Code with `MODE ask`, whose model is the fake
/// upstream's. Returns the upstream's directory, the upstream, the client, and
/// the session's ID.
#[cfg(target_os = "linux")]
fn start_session(scratch: &Scratch) -> (PathBuf, t1::started::Started, Client, String) {
    let (upstream, started) = build_with_key(scratch, "MODE ask\n");
    let (client, session) = open_session(scratch, &upstream);
    (upstream, started, client, session)
}

// Claude Code 2.1.323 takes the worktree it made only if two `stat`s of its
// directory give one inode number.
// spec(ap trace under Claude Code): When Claude Code moves its session file to another directory's folder, as it does when it enters or leaves a worktree and on `/cd`, the transcript goes on with the turns that come after.
#[cfg(target_os = "linux")]
#[test]
fn claude_code_enters_a_worktree_in_a_shared_repository() {
    let scratch = Scratch::new("worktree");
    let (upstream, _upstream) = build_with_key(&scratch, "MODE full\n");
    let project = scratch.root.join("project");
    fs::create_dir(&project).unwrap();
    for args in [
        &["init", "-q"][..],
        &["commit", "-q", "--allow-empty", "-m", "Start"],
    ] {
        let git = Command::new("git")
            .arg("-C")
            .arg(&project)
            .args(["-c", "user.name=A U Thor"])
            .args(["-c", "user.email=author@example.com"])
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(git.status.success(), "{git:?}");
    }
    let mut run = scratch.ap_command(&["run", "--share"]);
    run.arg(&project).args(["claude", "-p"]);
    run.arg(r#"calls: [{"name": "EnterWorktree", "input": {}}]"#);
    let ran = (reaching(run, &upstream).env("ANTHROPIC_API_KEY", FAKE_KEY))
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(ran.status.code(), Some(0), "{ran:?}");
    let asked = requests(&upstream);
    let result = (asked.iter())
        .find_map(|request| request.split_once(r#""type":"tool_result""#))
        .unwrap_or_else(|| panic!("no tool gave a result: {asked:?}"))
        .1;
    let entered = "The session is now working in the worktree.";
    assert!(result.contains(entered), "{result}");
    // It moved its session file then, and what came after is there too.
    let run = next_run(&scratch, "claude", &mut Vec::new());
    let turn = TracedTurn::read(&scratch, &run);
    let done = SessionUpdate::AgentMessage(Content::Text("done".to_owned()));
    assert!(turn.updates.contains(&done), "{}", turn.json);
}

/// Builds a Claude Code agent whose plugin has the servers `notes`, which
/// starts [`LATE`], and `stuck`, which never does. No server is in the file
/// that `--mcp-config` names. Returns what [`build_with_key`] does.
fn build_late(scratch: &Scratch) -> (PathBuf, t1::started::Started) {
    let line = plugin(scratch, "claude", "claude");
    late_servers(
        &scratch.root.join("claude/plugin"),
        "${CLAUDE_PLUGIN_ROOT}/server.sh",
        &[("notes", LATE), ("stuck", NEVER)],
    );
    build_with_key(scratch, line)
}

/// Runs the agent that [`build_with_key`] built without a terminal, on a
/// prompt whose turn calls no tool.
fn headless(scratch: &Scratch, upstream: &Path) {
    let run = scratch.ap_command(&["run", "claude", "-p", "stop: end_turn"]);
    let ran = (reaching(run, upstream).env("ANTHROPIC_API_KEY", FAKE_KEY))
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(ran.status.code(), Some(0), "{ran:?}");
}

/// Checks that the first prompt, which had its answer `waited` after a time
/// before Claude Code started, saw the late server of [`build_late`], and not
/// the one that held it for the whole limit. A request names a tool only once
/// its server has started, in its text when Claude Code defers the tool. It
/// names a server that is still starting as `plugin:tools:stuck`.
fn saw_late_server(upstream: &Path, waited: Duration) {
    let asked = requests(upstream).concat();
    assert!(asked.contains("mcp__plugin_tools_notes__note"), "{asked}");
    assert!(!asked.contains("mcp__plugin_tools_stuck__note"), "{asked}");
    assert!(waited >= guest::session::SERVERS_WITHIN, "{waited:?}");
}

// spec(MCP): In a headless run and in a session, the first prompt sees each MCP server that starts within 15 seconds of the harness starting its servers, whatever the harness, unless the harness's section under [Harnesses](#harnesses) says otherwise.
// spec(MCP): A server that neither starts nor fails holds the first prompt for at least those 15 seconds, and then the harness goes on without it.
// spec(MCP under Claude Code): When `--mcp-config` gives Claude Code no server, the adapter sets `CLAUDE_CODE_MCP_STARTUP_WAIT_MS` to `15000` in a headless run and in a session, so the first prompt waits for the servers that Claude Code finds on its own, such as a plugin's.
#[cfg(target_os = "linux")]
#[test]
fn a_headless_claude_code_run_s_first_prompt_waits_for_mcp_servers_to_start() {
    let scratch = Scratch::new("claude-mcp-late");
    let (upstream, _started) = build_late(&scratch);
    let started = Instant::now();
    headless(&scratch, &upstream);
    saw_late_server(&upstream, started.elapsed());
}

// spec(MCP): In a headless run and in a session, the first prompt sees each MCP server that starts within 15 seconds of the harness starting its servers, whatever the harness, unless the harness's section under [Harnesses](#harnesses) says otherwise.
// spec(MCP): A server that neither starts nor fails holds the first prompt for at least those 15 seconds, and then the harness goes on without it.
// spec(MCP under Claude Code): When `--mcp-config` gives Claude Code no server, the adapter sets `CLAUDE_CODE_MCP_STARTUP_WAIT_MS` to `15000` in a headless run and in a session, so the first prompt waits for the servers that Claude Code finds on its own, such as a plugin's.
#[cfg(target_os = "linux")]
#[test]
fn a_claude_code_session_s_first_prompt_waits_for_mcp_servers_to_start() {
    let scratch = Scratch::new("claude-session-late");
    let (upstream, _started) = build_late(&scratch);
    let opened = Instant::now();
    let (mut client, session) = open_session(&scratch, &upstream);
    let (events, reason, answer) = client.turn(&session, "stop: end_turn");
    assert_eq!(reason, "end_turn", "{events:?}\nanswer={answer:?}");
    saw_late_server(&upstream, opened.elapsed());
}

// spec(MCP): In a headless run and in a session, the first prompt sees each MCP server that starts within 15 seconds of the harness starting its servers, whatever the harness, unless the harness's section under [Harnesses](#harnesses) says otherwise.
// spec(MCP under Claude Code): When it gives one, Claude Code waits longer than that for every server, so the adapter leaves the variable out.
#[cfg(target_os = "linux")]
#[test]
fn claude_code_waits_longer_with_a_server_from_mcp() {
    let scratch = Scratch::new("claude-registered-late");
    let lines = [
        extensions(&scratch, "claude"),
        plugin(&scratch, "claude", "claude"),
    ];
    let directory = scratch.root.join("claude");
    late_servers(&directory.join("mcp"), SERVER_SCRIPT, &[("notes", LATER)]);
    // The plugin's starts last, so nothing but the harness's wait for it
    // holds the prompt then.
    late_servers(
        &directory.join("plugin"),
        "${CLAUDE_PLUGIN_ROOT}/server.sh",
        &[("jot", LATER + 3)],
    );
    let (upstream, _started) = build_with_key(&scratch, &lines.concat());
    headless(&scratch, &upstream);
    let asked = requests(&upstream).concat();
    for tool in ["mcp__notes__note", "mcp__plugin_tools_jot__note"] {
        assert!(asked.contains(tool), "{tool}: {asked}");
    }
}

// The fake model calls `Bash` in the first turn. The second turn's prompt
// names how the model's message stops, so the model calls nothing.
// spec(Sessions): Its harness starts in its own structured mode, takes one prompt after another, and stays open between turns.
// spec(ap acp): Each harness reports the agent's text, a tool call's start, and its result.
// spec(ap acp across harnesses): | The harness's commands, as `available_commands_update` | Its commands and skills, without those that it marks as only for a terminal | Its enabled skills. Its app server lists no slash commands, and gives one such as `/compact` to the model as text | The commands that it lists | The commands that it lists |
// spec(ap acp across harnesses): The commands of Claude Code and Codex also reach the client without a prompt, and the whole list comes again each time that it changes.
#[cfg(target_os = "linux")]
#[test]
fn claude_code_takes_turns_in_a_session_and_asks_before_it_runs_a_tool() {
    let scratch = Scratch::new("claude-session");
    let (_, _upstream, mut client, session) = start_session(&scratch);

    // The commands come with no prompt sent. The first turn starts with
    // Claude Code's word on which of them only work in a terminal, and brings
    // no second list, so the driver left out the same ones.
    let commands = loop {
        if let Some(commands) = common::listed_commands(&client.next()) {
            break commands;
        }
    };
    let lists = |name: &str| commands.iter().any(|command| command == name);
    assert!(lists("compact") && !lists("color"), "{commands:?}");

    let (first, reason, first_answer) = client.turn(&session, "Run the tool.");
    assert_eq!(reason, "end_turn", "{first:?}\nanswer={first_answer:?}");
    // Claude Code may ask while it reports the call, or after. The call
    // ends only once it is allowed, the model's text follows, and result
    // emits a usage_update carrying cumulative cost in USD.
    let order = kinds(&first);
    let place = |kind: &str| order.iter().position(|given| given == kind);
    let places = (
        place("tool_call"),
        place("session/request_permission"),
        place("tool_call_update"),
        place("agent_message_chunk"),
    );
    let (Some(call), Some(asked), Some(ended), Some(said)) = places else {
        panic!("{first:?}");
    };
    assert!(call < ended && asked < ended && ended < said, "{order:?}");
    let usage_updates: Vec<&Value> = first
        .iter()
        .filter(|m| {
            at(m, &["params", "update", "sessionUpdate"]).as_deref() == Some("usage_update")
        })
        .collect();
    assert!(
        !usage_updates.is_empty(),
        "expected usage_update on first Claude turn: {first:?}\nanswer={first_answer:?}"
    );
    assert_eq!(
        at(usage_updates[0], &["params", "update", "cost", "currency"]).as_deref(),
        Some("USD"),
        "{usage_updates:?}"
    );
    assert_eq!(
        order.len(),
        4 + usage_updates.len(),
        "unexpected messages: {first:?}"
    );
    let read_usage = |answer: &Value| {
        answer
            .get("result")
            .and_then(|r| acp::Answer::read_with_meta(acp::Method::Prompt, r).ok())
            .map(|(_, meta)| meta.usage)
            .unwrap_or_else(|| panic!("invalid prompt answer: {answer:?}"))
    };
    assert_eq!(
        read_usage(&first_answer),
        Some(acp::TurnUsage {
            input_tokens: Some(2),
            cached_read_tokens: None,
            cached_write_tokens: None,
            output_tokens: Some(6),
            thought_tokens: None,
        }),
        "first turn ap/usage mismatch: {first_answer:?}\nfirst={first:?}"
    );
    let (call, asked, ended) = (&first[call], &first[asked], &first[ended]);
    let title = at(call, &["params", "update", "title"]);
    assert_eq!(title.as_deref(), Some("echo the tool ran > tool-ran"));
    let id = at(call, &["params", "update", "toolCallId"]);
    assert_eq!(at(asked, &["params", "toolCall", "toolCallId"]), id);
    let options = asked.get("params").and_then(|params| params.get("options"));
    let options = options.and_then(Value::as_array).unwrap_or_default();
    let options: Vec<String> = (options.iter())
        .filter_map(|option| at(option, &["optionId"]))
        .collect();
    assert!(options.contains(&"allow_once".to_owned()), "{options:?}");
    assert!(options.contains(&"reject_once".to_owned()), "{options:?}");
    assert_eq!(at(ended, &["params", "update", "toolCallId"]), id);
    let status = at(ended, &["params", "update", "status"]);
    assert_eq!(status.as_deref(), Some("completed"), "{first:?}");
    let text = at(&first[said], &["params", "update", "content", "text"]);
    assert_eq!(text.as_deref(), Some("done"));
    // The tool ran once it was allowed, in the copy of the session's `cwd`.
    let wrote = scratch.ap(&["exec", &session, "cat", "/home/agent/project/tool-ran"]);
    assert_eq!(wrote.stdout, b"the tool ran\n", "{wrote:?}");

    let (second, reason, second_answer) = client.turn(&session, "stop: end_turn");
    assert_eq!(reason, "end_turn", "{second:?}\nanswer={second_answer:?}");
    let second_kinds = kinds(&second);
    assert_eq!(
        second_kinds,
        ["agent_message_chunk", "usage_update"],
        "{second:?}"
    );
    let text = at(&second[0], &["params", "update", "content", "text"]);
    assert_eq!(text.as_deref(), Some("done"));
    assert_eq!(
        at(&second[1], &["params", "update", "cost", "currency"]).as_deref(),
        Some("USD"),
        "{second:?}"
    );
    assert_eq!(
        read_usage(&second_answer),
        Some(acp::TurnUsage {
            input_tokens: Some(1),
            cached_read_tokens: None,
            cached_write_tokens: None,
            output_tokens: Some(3),
            thought_tokens: None,
        }),
        "second turn ap/usage mismatch: {second_answer:?}\nsecond={second:?}"
    );

    // Claude Code runs a command that comes as a prompt's text. This one says
    // what no model here does.
    let (third, reason, _) = client.turn(&session, "/context");
    assert_eq!(reason, "end_turn", "{third:?}");
    let ran = format!("{third:?}").contains("## Context Usage");
    assert!(ran, "{third:?}");
}

/// Has Claude Code start a turn of its own, and waits until that turn asks to
/// run a tool, which holds it open. The fake model leaves a command in the
/// background, which waits for a file. Once that ends, no prompt waits, so only
/// a turn of Claude Code's own can call the model and ask.
#[cfg(target_os = "linux")]
fn start_own_turn(scratch: &Scratch, client: &mut Client, session: &str) {
    let waits = r#"calls: [{"name":"Bash","input":{"command":"until [ -e /home/agent/go ]; do sleep 0.1; done","run_in_background":true}}]"#;
    let (first, reason, _) = client.turn(session, waits);
    assert_eq!(reason, "end_turn", "{first:?}");

    let go = scratch.ap(&["exec", session, "touch", "/home/agent/go"]);
    assert_eq!(go.status.code(), Some(0), "{go:?}");
    while at(&client.next(), &["method"]).as_deref() != Some("session/request_permission") {}
}

// A prompt and a cancel come behind a turn of Claude Code's own.
// spec(ap acp under Claude Code): Claude Code starts turns of its own, such as when a command that it left in the background ends.
// spec(ap acp under Claude Code): Such a turn answers no `session/prompt`, except one that Claude Code lets join it, which ends with it.
// spec(ap acp under Claude Code): A `session/cancel` for a prompt that waits behind such a turn stops both.
#[cfg(target_os = "linux")]
#[test]
fn claude_code_starts_a_turn_of_its_own_which_answers_no_prompt() {
    let scratch = Scratch::new("claude-own-turn");
    let (upstream, _upstream, mut client, session) = start_session(&scratch);
    // Claude Code most likely still starts, and then drops this prompt with no
    // `result`. If its turn has started, it ends as cancelled too.
    client.withdraw(&session, "Never start this.");

    start_own_turn(&scratch, &mut client, &session);
    client.withdraw(&session, "Never run this.");

    let (last, reason, _) = client.turn(&session, "thinking: the last turn");
    assert_eq!(reason, "end_turn", "{last:?}");
    let thought = |message: &Value| at(message, &["params", "update", "content", "text"]);
    let thoughts: Vec<String> = last.iter().filter_map(thought).collect();
    assert!(
        thoughts.contains(&"the last turn".to_owned()),
        "the answer is another turn's: {last:?}"
    );
    let ran = requests(&upstream);
    assert!(
        ran.iter()
            .all(|request| !request.contains("Never run this.")),
        "{ran:?}"
    );
}

// Claude Code notes in the conversation that a turn was interrupted, so the
// next request to the model holds that note only if the cancel stopped the
// turn. A cancel alone would only refuse the tool call, and the turn would go
// on. The agent in the background reads a pipe, which Claude Code doesn't ask
// about. A write to that pipe waits for its reader, so it ends only if the
// agent still runs.
// spec(ap acp under Claude Code): A `session/cancel` stops such a turn when no `session/prompt` is open, too.
// spec(ap acp under Claude Code): A `session/cancel` that stops a turn leaves running the agents that Claude Code left in the background, except with a version that can't spare them, such as 2.1.217.
#[cfg(target_os = "linux")]
#[test]
fn a_cancel_stops_a_turn_of_claude_codes_own_and_no_agent_in_the_background() {
    let scratch = Scratch::new("claude-cancel-own-turn");
    let (upstream, _upstream, mut client, session) = start_session(&scratch);
    let pipe = "/home/agent/project/pipe";
    let made = scratch.ap(&["exec", &session, "mkfifo", pipe]);
    assert_eq!(made.status.code(), Some(0), "{made:?}");
    let reads = r#"calls: [{"name":"Bash","input":{"command":"cat pipe","timeout":600000}}]"#;
    let agent = format!(
        r#"calls: [{{"name":"Agent","input":{{"description":"Read the pipe","prompt":{},"subagent_type":"general-purpose","run_in_background":true}}}}]"#,
        json::string(reads),
    );
    let (first, reason, _) = client.turn(&session, &agent);
    assert_eq!(reason, "end_turn", "{first:?}");
    // The agent makes its call during that turn, or after it.
    let reads = |message: &Value| {
        at(message, &["params", "update", "title"]).as_deref() == Some("cat pipe")
    };
    if !first.iter().any(reads) {
        while !reads(&client.next()) {}
    }

    start_own_turn(&scratch, &mut client, &session);
    client.cancel(&session);

    let (last, reason, _) = client.turn(&session, "thinking: the last turn");
    assert_eq!(reason, "end_turn", "{last:?}");
    let asked = requests(&upstream);
    let stopped = |request: &String| request.contains("[Request interrupted by user");
    assert!(asked.iter().any(stopped), "{asked:?}");

    let write = format!("echo the agent went on > {pipe}");
    let wrote = scratch.ap(&["exec", &session, "timeout", "300", "sh", "-c", &write]);
    assert_eq!(wrote.status.code(), Some(0), "no agent reads: {wrote:?}");
    let read = |message: &Value| {
        at(message, &["params", "update", "status"]).as_deref() == Some("completed")
            && format!("{message:?}").contains("the agent went on")
    };
    while !read(&client.next()) {}
}

// spec(AGENT across harnesses): | `claude` | The `model` of the first `system/init` event that `stream-json` writes, which comes as the session's first turn starts |
#[cfg(target_os = "linux")]
#[test]
fn claude_code_session_records_its_model_in_the_lockfile() {
    let scratch = Scratch::new("claude-model-lock");
    let pin = pin("claude");
    scratch.build(
        "claude",
        &format!(
            "AGENT claude:{}\nOS minimal\nNETWORK -\nMODE auto\nMODEL opus\n",
            pin.version
        ),
        &pin.lock,
    );
    let lockfile = scratch.root.join("claude/Agentfile.lock");
    let before = fs::read_to_string(&lockfile).unwrap();
    assert!(!before.contains("MODEL "), "{before}");

    let project = scratch.root.join("project");
    fs::create_dir(&project).unwrap();
    let mut client = Client::start(scratch.command(&guest_binary::ap()));
    let params = format!(
        r#"{{"cwd":{},"mcpServers":[],"_meta":{{"ap/agent":"claude"}}}}"#,
        json::string(project.to_str().unwrap()),
    );
    let id = client.request("session/new", &params);
    let started = client.answer(id).1;
    let session = at(&started, &["result", "sessionId"]).unwrap_or_else(|| panic!("{started:?}"));

    let id = client.prompt(&session, "Say hi.");
    let (_before, answer) = client.answer(id);
    drop(client);

    let after = fs::read_to_string(&lockfile).unwrap();
    let model_line = after
        .lines()
        .find(|line| line.starts_with("MODEL "))
        .unwrap_or_else(|| panic!("no MODEL line in Agentfile.lock:\n{after}\nanswer: {answer:?}"));
    let parts: Vec<&str> = model_line.split_whitespace().collect();
    assert_eq!(parts.len(), 3, "{model_line}");
    assert_eq!(parts[0], "MODEL", "{model_line}");
    assert_eq!(parts[1], "opus", "{model_line}");
    assert_ne!(
        parts[2], "opus",
        "expected resolved model, not alias: {model_line}"
    );
    assert!(
        parts[2].starts_with("claude-"),
        "expected resolved claude model name: {model_line}"
    );
}

/// What the control API needs of your host, to start one session, whose
/// run this command starts with the static `ap`.
struct OneSession(Mutex<Option<Command>>);

impl Host for OneSession {
    type Run = Session;

    fn agents(&self) -> Vec<AgentInfo> {
        Vec::new()
    }

    fn runs(&self) -> Vec<RunInfo> {
        Vec::new()
    }

    fn start(&self, start: &Start) -> Result<Started<Session>, Error> {
        let command = self.0.lock().unwrap().take().ok_or_else(|| Error {
            code: Error::INTERNAL,
            message: "this host starts one session".to_owned(),
            data: None,
        })?;
        ap::session::start(command, start)
    }

    fn warn(&self, warning: &str) {
        eprintln!("{warning}");
    }
}

/// A client of the control API, served on a thread of its own, which
/// answers each question with `allow_once`.
struct Client {
    to_server: Option<PipeWriter>,
    lines: Receiver<String>,
    server: Option<JoinHandle<()>>,
    sent: i64,
}

impl Client {
    /// A client that has sent `initialize`, and read its answer, whose
    /// session's run `command` starts.
    fn start(command: Command) -> Client {
        let (from_client, to_server) = io::pipe().unwrap();
        let (from_server, to_client) = io::pipe().unwrap();
        let host = OneSession(Mutex::new(Some(command)));
        let server = thread::spawn(move || control::serve(&host, None, from_client, to_client));
        let (lines, received) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(from_server).lines() {
                if lines.send(line.unwrap()).is_err() {
                    return;
                }
            }
        });
        let mut client = Client {
            to_server: Some(to_server),
            lines: received,
            server: Some(server),
            sent: 0,
        };
        let initialize = client.request("initialize", r#"{"protocolVersion":1}"#);
        client.answer(initialize);
        client
    }

    fn send(&mut self, line: &str) {
        writeln!(self.to_server.as_mut().unwrap(), "{line}").unwrap();
    }

    /// Sends a request for `method` with `params`, and returns its ID.
    fn request(&mut self, method: &str, params: &str) -> i64 {
        self.sent += 1;
        let line = format!(
            r#"{{"jsonrpc":"2.0","id":{},"method":"{method}","params":{params}}}"#,
            self.sent
        );
        self.send(&line);
        self.sent
    }

    /// The server's next message.
    fn next(&mut self) -> Value {
        let line = self.lines.recv_timeout(STARTS_WITHIN);
        let line = line.expect("the server's next line");
        json::parse(&line).unwrap_or_else(|| panic!("not JSON: {line}"))
    }

    /// The messages from the server before the answer to the request `id`,
    /// with each question answered, and the answer.
    fn answer(&mut self, id: i64) -> (Vec<Value>, Value) {
        let mut before = Vec::new();
        loop {
            let message = self.next();
            let method = message.get("method").and_then(Value::as_str);
            match (message.get("id"), method) {
                (Some(Value::Number(answered)), None) if *answered == id.to_string() => {
                    return (before, message);
                }
                (Some(asked), Some("session/request_permission")) => {
                    let asked = json::line(asked).unwrap();
                    self.send(&format!(
                        r#"{{"jsonrpc":"2.0","id":{asked},"result":{{"outcome":{{"outcome":"selected","optionId":"allow_once"}}}}}}"#
                    ));
                }
                _ => {}
            }
            before.push(message);
        }
    }

    /// Prompts `session` with `text`, and returns the request's ID.
    fn prompt(&mut self, session: &str, text: &str) -> i64 {
        let params = format!(
            r#"{{"sessionId":{},"prompt":[{{"type":"text","text":{}}}]}}"#,
            json::string(session),
            json::string(text),
        );
        self.request("session/prompt", &params)
    }

    /// Cancels the turn of `session`.
    fn cancel(&mut self, session: &str) {
        self.send(&format!(
            r#"{{"jsonrpc":"2.0","method":"session/cancel","params":{{"sessionId":{}}}}}"#,
            json::string(session),
        ));
    }

    /// Prompts `session` with `text`, cancels that at once, and waits for it
    /// to end as cancelled.
    fn withdraw(&mut self, session: &str, text: &str) {
        let id = self.prompt(session, text);
        self.cancel(session);
        let (_, answer) = self.answer(id);
        let reason = at(&answer, &["result", "stopReason"]);
        assert_eq!(reason.as_deref(), Some("cancelled"), "{answer:?}");
    }

    /// Takes a turn of `session` with `text`, and returns its updates and
    /// questions, its stop reason, and its raw prompt answer.
    fn turn(&mut self, session: &str, text: &str) -> (Vec<Value>, String, Value) {
        let id = self.prompt(session, text);
        let (before, answer) = self.answer(id);
        let reason = at(&answer, &["result", "stopReason"]);
        (
            before,
            reason.unwrap_or_else(|| panic!("{answer:?}")),
            answer,
        )
    }
}

impl Drop for Client {
    /// Hangs up, which stops the session's run, and waits for the server,
    /// which returns once the run has ended.
    fn drop(&mut self) {
        drop(self.to_server.take());
        if let Some(server) = self.server.take() {
            let _ = server.join();
        }
    }
}

/// The string at `path` in `value`.
fn at(value: &Value, path: &[&str]) -> Option<String> {
    let found = path.iter().try_fold(value, |value, name| value.get(name))?;
    found.as_str().map(str::to_owned)
}

/// The kind of each update of `messages`, and the method of each other one.
fn kinds(messages: &[Value]) -> Vec<String> {
    (messages.iter())
        .map(|message| {
            (at(message, &["params", "update", "sessionUpdate"]))
                .or_else(|| at(message, &["method"]))
                .unwrap_or_default()
        })
        .collect()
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

#[cfg(target_os = "linux")]
#[test]
fn claude_code_reads_system_text_at_4_mib_and_skips_past_it() {
    let scratch = Scratch::new("claude-system-limit");
    let upstream = scratch.root.join("upstream");
    let (_upstream, port) = start_upstream(&upstream);
    let pin = pin("claude");

    // Each turn is the run's own, with no other Claude Code in its VM. Two that
    // both read 4 MiB leave the guest too little memory for its page cache, so
    // one of them stalls, or the kernel kills it.
    let run_case = |agent: &str, start: &str, end: &str, size: usize| -> Vec<String> {
        let dir = scratch.root.join(agent);
        fs::create_dir_all(&dir).unwrap();
        // A build refuses `SYSTEM` files over 4 MiB in all, so a line of text
        // after the file takes `CLAUDE.md` to `size`.
        let line = format!("\n{end}\n");
        let file = padded_system(start, "FILE_END", size - line.len());
        fs::write(dir.join("system.md"), file).unwrap();
        scratch.build(
            agent,
            &format!(
                "AGENT claude:{}\nOS minimal\nMODE full\nSYSTEM ./system.md\nSYSTEM {end}\nAUTH key\n\
                 ENV ANTHROPIC_BASE_URL https://host.ap.internal:{port}\n{UPSTREAM_LINES}",
                pin.version
            ),
            &pin.lock,
        );
        common::forget_requests(&upstream);
        let run = scratch.ap_command(&["run", agent, "-p", "Say hi."]);
        let ran = reaching(run, &upstream)
            .env("ANTHROPIC_API_KEY", FAKE_KEY)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert_eq!(ran.status.code(), Some(0), "{ran:?}");
        assert_eq!(ran.stdout, b"done\n", "{ran:?}");
        requests(&upstream)
    };

    // At exactly 4 MiB (4,194,304 bytes), `~/.claude/CLAUDE.md` arrives whole.
    let kept = run_case(
        "claude-at-4mib",
        "CLAUDE_AT_START",
        "CLAUDE_AT_END",
        4 * 1024 * 1024,
    );
    assert!(
        kept.iter()
            .any(|r| r.contains("CLAUDE_AT_START") && r.contains("CLAUDE_AT_END")),
        "expected 4 MiB ~/.claude/CLAUDE.md to arrive whole"
    );

    // Past 4 MiB (4,194,305 bytes), Claude Code 2.1.323 skips `~/.claude/CLAUDE.md`.
    let kept = run_case(
        "claude-over-4mib",
        "CLAUDE_OVER_START",
        "CLAUDE_OVER_END",
        4 * 1024 * 1024 + 1,
    );
    assert!(!kept.is_empty());
    assert!(
        !kept
            .iter()
            .any(|r| r.contains("CLAUDE_OVER_START") || r.contains("CLAUDE_OVER_END")),
        "expected ~/.claude/CLAUDE.md past 4 MiB to be skipped"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn claude_code_lists_registered_mcp_and_plugin_and_ap_tool_names() {
    use std::os::unix::fs::PermissionsExt;

    let scratch = Scratch::new("claude-mcp-names");
    let pin = pin("claude");
    let dir = scratch.root.join("mcp-names");
    let mcp = dir.join("mcp");
    let plug = dir.join("plugin");
    fs::create_dir_all(&mcp).unwrap();
    fs::create_dir_all(plug.join(".claude-plugin")).unwrap();
    for server_dir in [&mcp, &plug] {
        let script = server_dir.join("server.sh");
        fs::write(&script, common::MCP_SERVER).unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    }
    fs::write(
        mcp.join(".mcp.json"),
        r#"{"mcpServers": {"my.notes": {"command": "./server.sh"}}}"#,
    )
    .unwrap();
    fs::write(
        plug.join(".claude-plugin/plugin.json"),
        r#"{"name": "my.tools"}"#,
    )
    .unwrap();
    fs::write(
        plug.join(".mcp.json"),
        r#"{"mcpServers": {"jot": {"command": "${CLAUDE_PLUGIN_ROOT}/server.sh"}}}"#,
    )
    .unwrap();
    scratch.build(
        "mcp-names",
        &format!(
            "AGENT claude:{}\nOS minimal\nNETWORK -\nMODE auto\nPOLICY +helper\nMCP ./mcp\nPLUGIN ./plugin\n",
            pin.version
        ),
        &pin.lock,
    );
    let mut run = Interactive::start(scratch.run("mcp-names"));
    let name = listed(&scratch, &mut run);
    let mut flags = ap::adapter::claude::mcp_arguments();
    flags.extend(plugin_arguments("my.tools"));
    let flags: Vec<&str> = flags.iter().map(String::as_str).collect();
    let init = init_event(&scratch, &name, &flags);
    for expected in [
        ap::adapter::mcp_tool_name(agentfile::Harness::Claude, None, "my.notes", "note"),
        ap::adapter::mcp_tool_name(agentfile::Harness::Claude, Some("my.tools"), "jot", "note"),
        ap::adapter::mcp_tool_name(
            agentfile::Harness::Claude,
            None,
            guest::mcp::NAME,
            "list_agents",
        ),
    ] {
        assert!(
            init.contains(&format!(r#""{expected}""#)),
            "missing {expected} in Claude init: {init}"
        );
    }
}

// spec(PERSIST across harnesses): Under Claude Code and Codex, `ap run --resume` also finds a session that ran in the same host directory when that had another path in the guest, such as before you renamed it and ran `ap build --replace`, and the session goes on at the new path.
// spec(ap trace): A resumed run's transcript holds only the turns that the run added (see [PERSIST](#persist)).
#[cfg(target_os = "linux")]
#[test]
fn claude_code_resumes_a_session_from_before_its_directory_was_renamed() {
    let scratch = Scratch::new("claude-renamed");
    let upstream = scratch.root.join("upstream");
    let (_upstream, port) = start_upstream(&upstream);
    let pin = pin("claude");
    scratch.build(
        "claude",
        &format!(
            "AGENT claude:{}\nOS minimal\nMODE full\nSHARE .\nPERSIST sessions\nAUTH key\n\
             ENV ANTHROPIC_BASE_URL https://host.ap.internal:{port}\n{UPSTREAM_LINES}",
            pin.version
        ),
        &pin.lock,
    );
    let mut seen = Vec::new();
    let mut run = |arguments: &[&str], prompt: &str| {
        let command = scratch.ap_command(&[&["run", "claude", "-p", prompt], arguments].concat());
        let ran = reaching(command, &upstream)
            .env("ANTHROPIC_API_KEY", FAKE_KEY)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert_eq!(ran.status.code(), Some(0), "{ran:?}");
        assert_eq!(ran.stdout, b"done\n", "{ran:?}");
        TracedTurn::read(&scratch, &next_run(&scratch, "claude", &mut seen))
    };
    run(&[], "thinking: before");
    scratch.rename("claude", "renamed");
    forget_requests(&upstream);

    // Claude Code goes on in the session's file, in the folder of the old name.
    let turn = run(&["--resume"], "thinking: after");
    let asked = Content::Text("thinking: after".to_owned());
    assert_eq!(turn.prompt, [asked], "{}", turn.json);
    let sent = requests(&upstream).concat();
    for said in ["thinking: before", "thinking: after", "/home/agent/renamed"] {
        assert!(sent.contains(said), "{said}: {sent}");
    }
}

// spec(ap trace): A resumed run's transcript holds only the turns that the run added (see [PERSIST](#persist)).
// spec(ap trace under Claude Code): A conversation that Claude Code copies into a new session, as `/branch` does, isn't in the transcript a second time.
#[cfg(target_os = "linux")]
#[test]
fn claude_code_headless_and_resumed_runs_have_transcripts() {
    let scratch = Scratch::new("claude-trace");
    let upstream = scratch.root.join("upstream");
    let (_upstream, port) = start_upstream(&upstream);
    let pin = pin("claude");
    scratch.build(
        "claude",
        &format!(
            "AGENT claude:{}\nOS minimal\nMODE full\nPERSIST sessions\nAUTH key\n\
             ENV ANTHROPIC_BASE_URL https://host.ap.internal:{port}\n{UPSTREAM_LINES}",
            pin.version
        ),
        &pin.lock,
    );

    let mut seen = Vec::new();
    let mut run_headless = |args: &[&str]| -> String {
        let cmd = scratch.ap_command(args);
        let ran = reaching(cmd, &upstream)
            .env("ANTHROPIC_API_KEY", FAKE_KEY)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert_eq!(ran.status.code(), Some(0), "{ran:?}");
        assert_eq!(ran.stdout, b"done\n", "{ran:?}");
        next_run(&scratch, "claude", &mut seen)
    };

    // 1. Headless run with a Bash tool call and final text (2 API requests).
    let run1 = run_headless(&["run", "claude", "-p", "Run the tool."]);

    let turn1 = TracedTurn::read(&scratch, &run1);
    let json1 = &turn1.json;
    assert_eq!(turn1.prompt, [Content::Text("Run the tool.".to_owned())]);
    let done = SessionUpdate::AgentMessage(Content::Text("done".to_owned()));
    let [
        SessionUpdate::ToolCall(call),
        SessionUpdate::ToolCallUpdate(ended),
        said,
        SessionUpdate::UsageUpdate(cost),
    ] = &turn1.updates[..]
    else {
        panic!("unexpected updates in run1:\n{json1}");
    };
    assert_eq!(call.title, "echo the tool ran > tool-ran", "{json1}");
    assert_eq!(
        (&ended.id, ended.status),
        (&call.id, Some(ToolStatus::Completed)),
        "{json1}"
    );
    assert_eq!(said, &done, "{json1}");
    assert!(
        cost.cost
            .as_ref()
            .is_some_and(|cost| cost.currency == "USD"),
        "{json1}"
    );
    assert_eq!(
        turn1.answer,
        Answer::Prompt {
            stop_reason: StopReason::EndTurn
        }
    );
    assert_eq!(turn1.meta.model.as_deref(), Some("fake"), "{json1}");
    assert_eq!(
        turn1.meta.usage,
        Some(acp::TurnUsage {
            input_tokens: Some(2),
            cached_read_tokens: None,
            cached_write_tokens: None,
            output_tokens: Some(6),
            thought_tokens: None,
        }),
        "run1 ap/usage mismatch:\n{json1}"
    );

    let rendered1 = rendered(&scratch, &run1);
    assert!(
        rendered1.starts_with(
            "> Run the tool.\ntool: echo the tool ran > tool-ran (completed)\ndone\n\
             turn: 2 in, 6 out, 8 total, model fake\n\
             run: 2 in, 6 out, 8 total, cost "
        ),
        "unexpected ap trace run1:\n{rendered1}"
    );
    assert!(rendered1.ends_with(" USD\n"), "{rendered1}");

    // 2. Resumed run appends a multi-block thinking + text turn (1 API request
    //    sharing one requestRef). Its transcript keeps only the new turn.
    let run2 = run_headless(&[
        "run",
        "--resume",
        "claude",
        "-p",
        "thinking: consider the options",
    ]);

    let turn2 = TracedTurn::read(&scratch, &run2);
    let json2 = &turn2.json;
    let asked = "thinking: consider the options";
    assert_eq!(turn2.prompt, [Content::Text(asked.to_owned())]);
    let thought = SessionUpdate::AgentThought(Content::Text("consider the options".to_owned()));
    let [thinks, said, SessionUpdate::UsageUpdate(_)] = &turn2.updates[..] else {
        panic!("unexpected updates in run2:\n{json2}");
    };
    assert_eq!((thinks, said), (&thought, &done), "{json2}");
    assert_eq!(turn2.answer, turn1.answer);
    assert_eq!(turn2.meta.model.as_deref(), Some("fake"), "{json2}");
    assert_eq!(
        turn2.meta.usage,
        Some(acp::TurnUsage {
            input_tokens: Some(1),
            cached_read_tokens: None,
            cached_write_tokens: None,
            output_tokens: Some(3),
            thought_tokens: None,
        }),
        "run2 ap/usage mismatch (same requestRef counted once):\n{json2}"
    );

    let rendered2 = rendered(&scratch, &run2);
    assert!(
        rendered2.starts_with(
            "> thinking: consider the options\ndone\n\
             turn: 1 in, 3 out, 4 total, model fake\n\
             run: 1 in, 3 out, 4 total, cost "
        ),
        "unexpected ap trace run2:\n{rendered2}"
    );
    assert!(rendered2.ends_with(" USD\n"), "{rendered2}");

    // 3. `--fork-session` copies the session into a new one, which adds a turn.
    let mut command = reaching(scratch.run("claude"), &upstream);
    command.env("ANTHROPIC_API_KEY", FAKE_KEY);
    let mut run = Interactive::start(command);
    let run3 = listed(&scratch, &mut run);
    let fork = "session=$(basename ~/.claude/projects/*/*.jsonl .jsonl) && \
                claude -p --resume \"$session\" --fork-session 'thinking: go on'";
    let forked = scratch.ap(&["exec", &run3, "sh", "-c", fork]);
    assert_eq!(forked.status.code(), Some(0), "{forked:?}");
    assert_eq!(forked.stdout, b"done\n", "{forked:?}");
    let stopped = scratch.ap(&["stop", &run3]);
    assert_eq!(stopped.status.code(), Some(0), "{stopped:?}");

    let turn3 = TracedTurn::read(&scratch, &run3);
    let json3 = &turn3.json;
    let asked = "thinking: go on";
    assert_eq!(turn3.prompt, [Content::Text(asked.to_owned())]);
    let thought = SessionUpdate::AgentThought(Content::Text("go on".to_owned()));
    let [thinks, said, SessionUpdate::UsageUpdate(_)] = &turn3.updates[..] else {
        panic!("unexpected updates in run3:\n{json3}");
    };
    assert_eq!((thinks, said), (&thought, &done), "{json3}");
    assert_eq!(turn3.answer, turn1.answer);
    assert_eq!(turn3.meta.usage, turn2.meta.usage, "{json3}");
}

/// Builds the agent `signed`, a Claude Code with `AUTH login` and the
/// instructions `lines`, which reaches the fake upstream at `proxy` alone.
/// The image holds the authority that signs the fake's certificates.
fn build_signed(scratch: &Scratch, upstream: &Path, proxy: SocketAddr, lines: &str) {
    let context = scratch.root.join("signed");
    fs::create_dir_all(&context).unwrap();
    fs::copy(upstream.join("ca.pem"), context.join("ca.pem")).unwrap();
    let pin = pin("claude");
    scratch.build(
        "signed",
        &format!(
            "AGENT claude:{}\nOS minimal\nMODE auto\nAUTH login\nNETWORK -\nNETWORK +{}\n\
             NETWORK -anthropic.com\nNETWORK -claude.ai\nNETWORK -claude.com\n\
             ADD ./ca.pem /opt/ca.pem\n{lines}",
            pin.version,
            proxy.ip(),
        ),
        &pin.lock,
    );
}

/// What `sh` wrote to standard output and error in the run `name`, once
/// `script` exits. Its Claude Code reaches Anthropic through the fake
/// upstream at `proxy`.
fn signed_shell(scratch: &Scratch, name: &str, proxy: SocketAddr, script: &str) -> String {
    let through = format!("HTTPS_PROXY=http://{proxy}");
    let trusts = "NODE_EXTRA_CA_CERTS=/opt/ca.pem";
    let ran = scratch.ap(&["exec", name, "env", &through, trusts, "sh", "-c", script]);
    [ran.stdout, ran.stderr]
        .map(|bytes| String::from_utf8(bytes).unwrap())
        .concat()
}

// Claude Code replaces a file by rename. `settings.json` and `CLAUDE.md` are
// the image's, mounted over the share, so the kernel refuses that rename.
// spec(PERSIST): While a run lasts, the store also holds files that it doesn't keep: with `PERSIST home` and no `AUTH login`, the harness's login files, and with `AUTH login` and no `PERSIST home`, the rest of what the harness writes in the directory of its sign-in, such as `~/.claude/history.jsonl`.
// spec(PERSIST): Files the adapter manages (the harness binary and its generated configuration) are regenerated from the image on every run.
// spec(PERSIST across harnesses): | `sessions` | Conversation history, so runs can resume | `~/.claude/projects` | `~/.codex/sessions` | `~/.gemini/antigravity-cli/conversations` | `~/.local/share/opencode/opencode.db` |
#[cfg(target_os = "linux")]
#[test]
fn claude_code_saves_its_files_with_auth_login() {
    let scratch = Scratch::new("claude-login-files");
    let upstream = scratch.root.join("upstream");
    let (_upstream, _, proxy) = start_proxy_upstream(&upstream);
    let market = scratch.root.join("signed/market/.claude-plugin");
    fs::create_dir_all(&market).unwrap();
    let listing = r#"{"name":"local","owner":{"name":"t2"},"plugins":[]}"#;
    fs::write(market.join("marketplace.json"), listing).unwrap();
    let edit = r#"calls: [{"name":"Read","input":{"file_path":"/home/agent/.claude/CLAUDE.md"}},{"name":"Edit","input":{"file_path":"/home/agent/.claude/CLAUDE.md","old_string":"careful","new_string":"thorough"}}]"#;
    for (persist, keeps_sessions) in [("", false), ("PERSIST sessions\n", true)] {
        let lines = format!("ADD ./market\nSYSTEM Be careful.\n{persist}");
        build_signed(&scratch, &upstream, proxy, &lines);
        let sh = |name: &str, script: &str| signed_shell(&scratch, name, proxy, script);
        let state = "cat ~/.claude/.claude.json";
        let settings = "cat ~/.claude/settings.json";
        let system = "cat ~/.claude/CLAUDE.md";
        let sessions = "grep -rl thorough ~/.claude/projects";

        let mut first = Interactive::start(scratch.run("signed"));
        let name = listed(&scratch, &mut first);
        reaches_its_prompt(&mut first);
        stop_claude(&scratch, &name);
        let kept = format!("printf %s '{FAKE_SIGN_IN}' > ~/.claude/.credentials.json");
        assert_eq!(sh(&name, &kept), "");
        let added = sh(&name, "claude mcp add --scope user left -- /bin/true");
        assert!(sh(&name, state).contains(r#""left""#), "{added}");
        let added = sh(&name, "claude plugin marketplace add ~/market");
        assert!(sh(&name, settings).contains(r#""local""#), "{added}");
        let asked = format!("claude --dangerously-skip-permissions -p '{edit}'");
        let edited = sh(&name, &asked);
        assert_eq!(sh(&name, system), "Be thorough.\n", "{edited}");
        assert!(sh(&name, sessions).contains(".jsonl"), "{edited}");
        let stopped = scratch.ap(&["stop", &name]);
        assert_eq!(stopped.status.code(), Some(0), "{stopped:?}");
        drop(first);

        let mut later = Interactive::start(scratch.run("signed"));
        let name = listed(&scratch, &mut later);
        assert!(sh(&name, state).contains(r#""left""#), "{persist}");
        assert!(!sh(&name, settings).contains(r#""local""#), "{persist}");
        assert_eq!(sh(&name, system), "Be careful.\n", "{persist}");
        let found = sh(&name, sessions);
        assert_eq!(found.contains(".jsonl"), keeps_sessions, "{found}");
        drop(later);
        let reset = scratch.ap(&["reset", "signed"]);
        assert_eq!(reset.status.code(), Some(0), "{reset:?}");
    }
}

// One run takes each lock as Claude Code does, by making a directory. It sets
// the lock's time of change far in the future, so the lock never counts as one
// that a dead process left. Each run's own Claude Code is stopped by then, so
// it saves nothing. It holds neither lock, because the stop waits for the
// state's, and there is no sign-in to refresh yet.
// spec(PERSIST under Claude Code): With `AUTH login`, Claude Code's locks for saving `.claude.json` and for refreshing the sign-in are kept beside those files, so while one run of an agent holds either, no other run of the agent does what it guards.
// spec(PERSIST across harnesses): | Locks between runs | `AUTH login` | `~/.claude/.claude.json.lock` and `~/.claude/.oauth_refresh.lock` | `~/.codex/auth.lock` and `~/.codex/auth.json.lock` | None | None |
#[cfg(target_os = "linux")]
#[test]
fn claude_code_s_locks_hold_between_runs() {
    let scratch = Scratch::new("claude-login-locks");
    let upstream = scratch.root.join("upstream");
    let (_upstream, _, proxy) = start_proxy_upstream(&upstream);
    build_signed(&scratch, &upstream, proxy, "");
    let sh = |name: &str, script: &str| signed_shell(&scratch, name, proxy, script);
    let mut first = Interactive::start(scratch.run("signed"));
    let holder = listed(&scratch, &mut first);
    let mut second = Interactive::start(scratch.run("signed"));
    let mut other = String::new();
    second.wait_until("`ap ps` to list both runs", STARTS_WITHIN, |_| {
        let listed = String::from_utf8(scratch.ap(&["ps"]).stdout).unwrap();
        let found = (listed.lines().skip(1))
            .filter_map(|row| row.split_whitespace().next())
            .find(|name| *name != holder);
        found.is_some_and(|name| {
            other = name.to_owned();
            true
        })
    });
    reaches_its_prompt(&mut first);
    reaches_its_prompt(&mut second);
    stop_claude(&scratch, &holder);
    stop_claude(&scratch, &other);

    // A sign-in that expired long ago, so Claude Code refreshes it first.
    let expired = FAKE_SIGN_IN.replace("4102444800000", "1");
    assert_ne!(expired, FAKE_SIGN_IN);
    let hold = format!(
        "cd ~/.claude && mkdir .claude.json.lock .oauth_refresh.lock && \
         touch -d 2099-01-01 .claude.json.lock .oauth_refresh.lock && \
         printf %s '{expired}' > .credentials.json"
    );
    assert_eq!(sh(&holder, &hold), "");
    let save = "claude mcp add --scope user right -- /bin/true";
    let saved = "grep -c '\"right\"' ~/.claude/.claude.json";
    let refreshed =
        || (requests(&upstream).iter()).any(|request| request.starts_with("POST /v1/oauth/token "));
    let refused = sh(&other, save);
    assert!(refused.contains("was not saved"), "{refused}");
    assert_eq!(sh(&other, saved), "0\n");
    let refused = sh(&other, "claude -p 'Say hi.'");
    assert!(refused.contains("another Claude Code process"), "{refused}");
    assert!(!refreshed(), "{:?}", requests(&upstream));

    let release = "cd ~/.claude && rmdir .claude.json.lock .oauth_refresh.lock";
    assert_eq!(sh(&holder, release), "");
    let done = sh(&other, save);
    assert_eq!(sh(&holder, saved), "1\n", "{done}");
    let done = sh(&other, "claude -p 'Say hi.'");
    assert!(refreshed(), "{done}");
}
