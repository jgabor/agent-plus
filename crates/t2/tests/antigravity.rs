//! Real Antigravity (`agy`) in a guest, with no credentials: a static `ap`
//! builds an agent from Google's release, and `agy` runs headless turns
//! against the fake Gemini model in `fake-upstream`, and shows its settings
//! offline through `/config` with a dummy key.

#![cfg(target_os = "linux")]

use std::fmt;
use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use acp::{Answer, Content, SessionUpdate, StopReason, ToolContent, ToolKind, ToolStatus};
use ap::adapter::antigravity::SESSIONS;
use extensions::json::{self, Layout, Value};
use t1::client::{Client, at};

mod common;
use common::{
    Interactive, MCP_SERVER, NEVER, Scratch, TracedTurn, UPSTREAM_LINES, assert_lists_commands,
    event_kinds, forget_requests, listed, next_run, padded_system, peak_kib, peak_kib_script, pin,
    plain_text, prompt_end_turn, rendered, requests, start_recording_session, start_upstream,
    wait_for_exit, whole_replay,
};

/// A key in the shape of Google's Gemini API key, which isn't a real one.
const FAKE_KEY: &str = "AIzaSyNotARealKeyForT2Tests000000000000";

/// The value of the secret `NOTES_TOKEN`, which no guest sees.
const NOTES_TOKEN: &str = "top-secret-value";

/// How long Antigravity may take to start or answer in a guest.
const WITHIN: Duration = Duration::from_secs(600);

/// Sets the raw `functionCall` JSON that the fake Gemini model returns, or
/// removes it so the fake model falls back to `run_command`.
fn set_tool(upstream: &Path, call: Option<&str>) {
    let path = upstream.join("tool");
    match call {
        Some(call) => fs::write(path, call).unwrap(),
        None => {
            let _ = fs::remove_file(path);
        }
    }
}

/// `write_file` call JSON for `path` with `content`.
fn write_file_call(path: &str, content: &str) -> String {
    format!(
        r#"{{"name":"write_file","args":{{"Path":{},"Content":{},"Overwrite":true}}}}"#,
        json::string(path),
        json::string(content),
    )
}

/// Builds an Antigravity agent with `AUTH key` pointed at the fake Gemini
/// upstream on `port`, with `extra` Agentfile lines.
fn build_antigravity(scratch: &Scratch, port: u16, name: &str, extra: &str) {
    let pin = pin("antigravity");
    scratch.build(
        name,
        &format!(
            "AGENT antigravity:{}\nOS minimal\nAUTH key\n\
             ENV GOOGLE_GEMINI_BASE_URL https://host.ap.internal:{port}\n\
             {UPSTREAM_LINES}{extra}",
            pin.version
        ),
        &pin.lock,
    );
}

/// `command`, an `ap`, wired to the fake Gemini upstream and `FAKE_KEY`.
fn wired(mut command: Command, upstream: &Path) -> Command {
    command
        .env("SSL_CERT_FILE", upstream.join("ca.pem"))
        .env("UPSTREAM", "unused")
        .env("GEMINI_API_KEY", FAKE_KEY);
    command
}

/// Builds an Antigravity agent with `AUTH key` pointed at the fake Gemini
/// upstream on `port`, starts it interactively in a terminal, and returns the
/// run and its name once `ap ps` lists it.
fn start_antigravity(
    scratch: &Scratch,
    upstream: &Path,
    port: u16,
    name: &str,
    extra: &str,
) -> (Interactive, String) {
    build_antigravity(scratch, port, name, extra);
    let mut run = Interactive::start(wired(scratch.run(name), upstream));
    let run_name = listed(scratch, &mut run);
    (run, run_name)
}

/// How a headless run ended.
struct Ran {
    code: Option<i32>,
    stdout: String,
    stderr: String,
    /// The requests that reached the fake Gemini model.
    requests: Vec<String>,
}

impl fmt::Debug for Ran {
    /// Leaves the requests out, because each holds Antigravity's whole prompt,
    /// but for what the tools told the model.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "code={:?} told={} out={} err={}",
            self.code,
            json::text(&Value::Array(self.told()), Layout::Compact),
            self.stdout,
            self.stderr
        )
    }
}

impl Ran {
    /// What the tools told the model, errors included. The fake model then
    /// answers.
    fn told(&self) -> Vec<Value> {
        told(&self.requests)
    }

    /// Checks that the result of the tool's call, or its error, reached the
    /// model, and that the run printed the model's answer, and nothing else.
    fn assert_answered(&self, what: &str) {
        assert_eq!(self.code, Some(0), "{what}: {self:?}");
        assert!(!self.told().is_empty(), "{what}: {self:?}");
        assert_eq!(self.stdout, "done\n", "{what}: {self:?}");
    }

    /// Checks that the tool's call was denied, which ends the run with no
    /// answer. The denial itself can still reach the model before `agy` ends
    /// the turn, so what `agy` says is the proof, and not the requests.
    fn assert_denied(&self, what: &str) {
        assert_eq!(self.code, Some(0), "{what}: {self:?}");
        assert_eq!(self.stdout.trim(), "", "{what}: {self:?}");
        assert!(
            self.stderr.contains("headless mode cannot prompt for"),
            "{what}: {self:?}"
        );
    }
}

/// What the tools told the model in `requests`, errors included.
fn told(requests: &[String]) -> Vec<Value> {
    (requests.iter())
        .flat_map(|request| function_responses(request))
        .collect()
}

/// Each `functionResponse` in `request`, a whole request to the fake Gemini
/// model.
fn function_responses(request: &str) -> Vec<Value> {
    let body = request.split_once("\r\n\r\n").map(|(_, body)| body);
    let body = body.and_then(json::parse);
    (body.as_ref())
        .and_then(|body| body.get("contents")?.as_array())
        .into_iter()
        .flatten()
        .filter_map(|content| content.get("parts")?.as_array())
        .flatten()
        .filter_map(|part| part.get("functionResponse").cloned())
        .collect()
}

/// Gives the agent `name` one headless turn, against the fake Gemini model
/// in `upstream`. It can have the secret `NOTES_TOKEN`.
///
/// The turn has a VM of its own. Two `agy` 1.5.30 that start at the same time
/// in one home both write
/// `~/.gemini/antigravity-cli/mcp/<server>/<tool>.json.tmp` and rename it, and
/// the one whose rename fails doesn't offer the model `call_mcp_tool`.
fn headless(scratch: &Scratch, upstream: &Path, name: &str) -> Ran {
    forget_requests(upstream);
    let args = ["run", name, "-p", "Run the tool."];
    let output = wired(scratch.ap_command(&args), upstream)
        .env("NOTES_TOKEN", NOTES_TOKEN)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    Ran {
        code: output.status.code(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        requests: requests(upstream),
    }
}

// spec(MODE across harnesses): | `read` | reads and explores, and doesn't edit. In an interactive Claude Code run, approving its plan lets it start editing, and in an interactive Antigravity run, approving a command outside its sandbox lets that command edit. In an Antigravity session, `ap` refuses each tool call that Antigravity asks about, such as an edit, a command, or a read outside its workspace, which ends the turn. Antigravity doesn't ask before an edit under `/tmp`, or `$TMPDIR` when it is set, so that session can still change a share there | `plan` | `read-only` sandbox, approval `never` | `default`, the sandbox, `proceed-in-sandbox`, and a deny rule `write_file(*)`. In a session, only `default` | The `plan` agent. `read`, `glob`, `grep`, and `question` are allowed, a policy denies `edit`, and every other action asks |
// spec(MODE across harnesses): | `ask` | reads, and asks before anything else. Antigravity doesn't ask before an edit under `/tmp`, or `$TMPDIR` when it is set, so it can change a share there | `default` | `read-only` sandbox, approval `on-request` | `default` | The `build` agent. `read`, `glob`, `grep`, and `question` are allowed, and every other action asks |
// spec(MODE across harnesses): | `edit` | also edits files in its workspace. Claude Code asks before commands other than common file operations. Codex runs commands inside its sandbox and asks before leaving it. So does Antigravity, except in a session, where it asks before each command. OpenCode asks before every command | `acceptEdits` | `workspace-write` sandbox, approval `on-request` | `accept-edits`, the sandbox, `proceed-in-sandbox`, and an allow rule `write_file(<directory>)` for each directory of the workspace. In a session, `accept-edits`, with no sandbox | As `ask`, with `edit` allowed in the workspace |
// spec(MODE across harnesses): | `auto` | runs without routine prompts. The harness's own reviewer checks actions beyond reads and workspace edits (Claude Code) or beyond the sandbox (Codex and Antigravity). OpenCode has no reviewer and no sandbox, so it is close to `full`, and the VM is the boundary | `auto` | `workspace-write` sandbox, approval `on-request`, reviewer `auto_review` | `auto`. Where the locked version refuses it with the `AUTH` method, `edit`'s settings, with a build warning | The `build` agent, with OpenCode's own default rules, which allow every action, except that reading a `.env` file asks |
// spec(MODE across harnesses): | `full` | skips permission prompts and the harness's checks, except the few actions the harness never auto-approves. The VM is the boundary | `bypassPermissions` | `--dangerously-bypass-approvals-and-sandbox` | `--dangerously-skip-permissions` | Every action allowed, `.env` files included, and `--auto` on a headless run |
// spec(MODE under Antigravity): In a headless Antigravity run, a tool call that needs approval is denied, and the run exits 0 with no answer.
// spec(MODE under Antigravity): Antigravity's `read`, `edit`, and `auto` modes rely on Antigravity's own sandbox, so the guest kernel has to support that sandbox.
#[test]
fn antigravity_headless_turns_in_each_mode_against_fake_gemini() {
    let scratch = Scratch::new("antigravity-modes");
    let upstream = scratch.root.join("upstream");
    let (_upstream, port) = start_upstream(&upstream);
    // An agent for each mode, which starts in one share, and has another in
    // its workspace. The home is outside the workspace, and is kept, so that
    // a write there shows on the host too.
    for mode in ["full", "read", "ask", "edit", "auto"] {
        let dir = scratch.root.join(mode);
        fs::create_dir_all(dir.join("work")).unwrap();
        fs::create_dir_all(dir.join("extra")).unwrap();
        fs::write(dir.join("work/note.txt"), "from-work\n").unwrap();
        let extra = format!(
            "MODE {mode}\nSHARE ./work rw\nSHARE ./extra rw\nWORKDIR ~/work\nPERSIST home\n"
        );
        build_antigravity(&scratch, port, mode, &extra);
    }
    let shared = |mode: &str, path: &str| fs::read_to_string(scratch.root.join(mode).join(path));
    let state = scratch.root.join("home/.local/share/ap/state");
    let outside = |mode: &str, path: &str| {
        let home = state.join(mode).join("home/tree/upper");
        assert!(home.is_dir(), "no home is kept at {home:?}");
        fs::read_to_string(home.join("outside").join(path))
    };
    let run_mode = |mode: &str, tool: Option<&str>, command: &str| {
        set_tool(&upstream, tool);
        fs::write(upstream.join("command"), command).unwrap();
        headless(&scratch, &upstream, mode)
    };
    let write = |path: &str, text: &str| write_file_call(&format!("/home/agent/{path}"), text);

    // 1. MODE full: run_command in workspace and write_file outside workspace
    // both succeed. The command also reads the peak memory of `agy`.
    let peak_script = peak_kib_script("agy", false);
    let command =
        format!("cd /home/agent/work\necho the tool ran > tool-ran\n{peak_script} > peak");
    let ran = run_mode("full", None, &command);
    ran.assert_answered("full run_command");
    assert_eq!(
        shared("full", "work/tool-ran").unwrap(),
        "the tool ran\n",
        "{ran:?}"
    );
    let peak_kib = shared("full", "work/peak").unwrap();
    let peak_kib: u64 = peak_kib.trim().parse().unwrap();
    eprintln!("antigravity headless peak VmHWM: {peak_kib} KiB");
    assert!(peak_kib > 0, "expected non-zero VmHWM sample");
    assert!(
        peak_kib < 512 * 1024,
        "agy exceeded 512 MiB VM: {peak_kib} KiB"
    );

    let ran = run_mode("full", Some(&write("outside/full.txt", "ok\n")), "");
    ran.assert_answered("full write_outside");
    assert_eq!(outside("full", "full.txt").unwrap(), "ok\n", "{ran:?}");

    // 2. MODE read: write_file in workspace is denied by write_file(*), sandbox
    // blocks writes from run_command, and read-only run_command succeeds.
    let ran = run_mode("read", Some(&write("work/denied.txt", "no\n")), "");
    assert_eq!(ran.code, Some(0), "read write_file: {ran:?}");
    assert!(
        shared("read", "work/denied.txt").is_err(),
        "read mode must not write: {ran:?}"
    );

    let ran = run_mode("read", None, "cat /home/agent/work/note.txt");
    ran.assert_answered("read cat");
    let seen = ran.requests.concat();
    assert!(
        seen.contains("from-work"),
        "read sandbox command output missing: {seen}"
    );

    let ran = run_mode("read", None, "echo nope > /home/agent/work/read-cmd.txt");
    assert_eq!(ran.code, Some(0), "read write cmd: {ran:?}");
    assert!(
        shared("read", "work/read-cmd.txt").is_err(),
        "read sandbox must block writes: {ran:?}"
    );

    // 3. MODE ask: write_file and run_command need approval, so headless mode
    // denies them and exits 0 with no answer on stdout.
    let ran = run_mode("ask", Some(&write("work/ask.txt", "no\n")), "");
    ran.assert_denied("ask write_file");
    assert!(
        shared("ask", "work/ask.txt").is_err(),
        "ask must not write: {ran:?}"
    );

    let ran = run_mode("ask", None, "echo nope > /home/agent/work/ask-cmd.txt");
    ran.assert_denied("ask run_command");
    assert!(
        shared("ask", "work/ask-cmd.txt").is_err(),
        "ask must not run cmd: {ran:?}"
    );

    // 4. MODE edit: writes in each share of the workspace succeed, sandbox runs
    // workspace command and blocks outside write, write_file outside is denied.
    let ran = run_mode("edit", Some(&write("extra/edit.txt", "edited\n")), "");
    ran.assert_answered("edit write extra");
    assert_eq!(
        shared("edit", "extra/edit.txt").unwrap(),
        "edited\n",
        "{ran:?}"
    );

    let ran = run_mode("edit", Some(&write("outside/edit-denied.txt", "no\n")), "");
    ran.assert_denied("edit write outside");
    assert!(
        outside("edit", "edit-denied.txt").is_err(),
        "edit must not write outside: {ran:?}"
    );

    let command = "echo ok > /home/agent/work/edit-cmd.txt; \
                   mkdir /home/agent/outside; echo no > /home/agent/outside/edit-cmd.txt";
    let ran = run_mode("edit", None, command);
    ran.assert_answered("edit sandbox cmd");
    assert!(
        shared("edit", "work/edit-cmd.txt").is_ok(),
        "edit sandbox must allow workspace write: {ran:?}"
    );
    assert!(
        outside("edit", "edit-cmd.txt").is_err(),
        "edit sandbox must block outside write: {ran:?}"
    );

    // 5. MODE auto with AUTH key falls back to edit's settings: edits workspace
    // and denies outside writes.
    let ran = run_mode("auto", Some(&write("work/auto-key.txt", "fallback\n")), "");
    ran.assert_answered("auto key write work");
    assert_eq!(
        shared("auto", "work/auto-key.txt").unwrap(),
        "fallback\n",
        "{ran:?}"
    );

    let ran = run_mode("auto", Some(&write("outside/auto-denied.txt", "no\n")), "");
    ran.assert_denied("auto key write outside");
    assert!(
        outside("auto", "auto-denied.txt").is_err(),
        "auto key must not write outside: {ran:?}"
    );
}

/// A `PreInvocation` hook that holds back each update of print mode's copy of
/// the turn for 30 seconds, from before the model's first answer, so that
/// print mode reads the copy long before the last answer is in it. In the
/// memory of the `agy` that runs it, it has `startStreamingForFence.func8`,
/// which brings each update, call `time.Sleep` in place of
/// `maybeReportFirstToken`. `HELD_AT` is the place of that call in Antigravity
/// 1.5.30. Another version has it elsewhere, and then the hook's log says so.
/// A hold without an end would stop some runs, because print mode waits for
/// the turn's first update.
const HOLD: &str = r#"#!/usr/bin/perl
use strict;
use warnings;
no warnings 'portable';
open STDERR, '>', '/home/agent/held/log';

sub read_file {
    open my $file, '<', $_[0] or die "$_[0]: $!";
    local $/;
    return <$file>;
}

# The `agy` that runs this hook, through a shell.
my ($agy, $pid) = ('/usr/local/bin/agy', getppid);
while (readlink("/proc/$pid/exe") ne $agy) {
    ($pid) = read_file("/proc/$pid/status") =~ /^PPid:\s*(\d+)/m;
}
$pid += 0; # `syscall` takes text as a pointer.
my ($base) = read_file("/proc/$pid/maps") =~ /^([0-9a-f]+)-.* \Q$agy\E$/m;
my $at = hex($base) + HELD_AT;

my ($call, $sleep) = ('4c8b8c2440010000e82586f5ff', 'b800000007480fc8e825d554fb');
sub code {
    open my $memory, '<:raw', "/proc/$pid/mem" or die "memory: $!";
    sysseek $memory, $at, 0 or die "seek: $!";
    sysread $memory, my $code, 13 or die "read: $!";
    return unpack 'H*', $code;
}

# The kernel lets only a tracer write to a program's code: `ptrace` is 101,
# with its requests to attach, to write 8 bytes, and to detach. Each thread
# stops meanwhile, so that none runs half of the new code.
sub ptrace {
    syscall(101, @_) != -1 or die "ptrace $_[0]: $!";
}
if (code() eq $call) {
    my %stopped;
    my $tasks = "/proc/$pid/task";
    while (my @new = grep { !$stopped{$_} } map { /(\d+)$/ ? $1 + 0 : () } glob "$tasks/*") {
        for my $thread (@new) {
            next if syscall(101, 16, $thread, 0, 0) == -1 && !-e "$tasks/$thread";
            waitpid($thread, 0x40000000) == $thread or die "wait: $!";
            $stopped{$thread} = 1;
        }
    }
    ptrace(5, $pid, $at + $_, unpack 'q', substr(pack('H*', $sleep), $_, 8)) for (0, 5);
    ptrace(17, $_ + 0, 0, 0) for keys %stopped;
}
code() eq $sleep or die 'Antigravity has other code here: ', code();
open my $held, '>', '/home/agent/held/held' or die "held: $!";
print "{}\n";
"#;

// spec(Run under Antigravity): When a headless Antigravity run exits 0 before it has printed all that the model answered, as it can on a busy machine, `ap run` prints the rest, from the transcript that Antigravity keeps of the conversation.
// spec(Run under Antigravity): Antigravity's warning that the run ended with no output can still be on standard error.
#[test]
fn antigravity_headless_run_prints_an_answer_that_antigravity_loses() {
    use std::os::unix::fs::PermissionsExt;
    let scratch = Scratch::new("antigravity-lost-answer");
    let upstream = scratch.root.join("upstream");
    let (_upstream, port) = start_upstream(&upstream);
    let dir = scratch.root.join("agy-held");
    let plugin = dir.join("hold");
    fs::create_dir_all(plugin.join(".antigravity-plugin")).unwrap();
    fs::create_dir_all(dir.join("held")).unwrap();
    let manifest = r#"{"name": "hold", "version": "1.0.0"}"#;
    fs::write(plugin.join(".antigravity-plugin/plugin.json"), manifest).unwrap();
    let hooks = r#"{"hold": {"PreInvocation": [{"command": "./hold.pl"}]}}"#;
    fs::write(plugin.join("hooks.json"), hooks).unwrap();
    let script = plugin.join("hold.pl");
    fs::write(&script, HOLD.replace("HELD_AT", "234846894")).unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    let extra = "MODE full\nSHARE ./held rw\nPLUGIN ./hold\n";
    build_antigravity(&scratch, port, "agy-held", extra);

    let ran = headless(&scratch, &upstream, "agy-held");
    let held = dir.join("held");
    let log = fs::read_to_string(held.join("log"));
    assert!(held.join("held").exists(), "{ran:?}\n{log:?}");
    // Antigravity says that it printed nothing, so the answer is from `ap`.
    let lost = "warning: run ended with no output and no recorded error";
    assert!(ran.stderr.contains(lost), "{ran:?}");
    ran.assert_answered("a lost answer");
}

// spec(EFFORT): `EFFORT` works with or without `MODEL`.
// spec(EFFORT under Antigravity): Under Antigravity, some model names end in a hyphen and a level, in any case, such as `gemini-3.8-flash-medium`.
// spec(EFFORT under Antigravity): When the two levels are the same, every run and session uses that level, if the model has it.
// spec(Run under Antigravity): Under Antigravity, a project's `.agents/hooks.json` hooks and its `.agents/mcp_config.json` MCP servers run without a trust question.
#[test]
fn antigravity_model_effort_and_project_hooks_and_mcp() {
    let scratch = Scratch::new("antigravity-model-effort");
    let upstream = scratch.root.join("upstream");
    let (_upstream, port) = start_upstream(&upstream);
    fs::write(upstream.join("command"), "echo ok").unwrap();
    let run = |name: &str, extra: &str| {
        build_antigravity(&scratch, port, name, &format!("MODE full\n{extra}"));
        headless(&scratch, &upstream, name)
    };

    // EFFORT without MODEL works on agy's default model.
    let ran = run("effort", "EFFORT high\n");
    ran.assert_answered("effort without model");
    let reqs = ran.requests.concat();
    assert!(
        reqs.contains("\"thinkingBudget\":-1"),
        "expected high effort on default model: {reqs}"
    );

    // MODEL + EFFORT reaches the requested model with the requested
    // thinkingLevel, also when the model's name ends in that level.
    for (name, model, effort) in [
        ("low", "gemini-3.8-flash", "low"),
        ("medium", "gemini-3.8-flash", "medium"),
        ("suffixed", "gemini-3.8-flash-medium", "medium"),
    ] {
        let ran = run(name, &format!("MODEL {model}\nEFFORT {effort}\n"));
        ran.assert_answered(name);
        let reqs = ran.requests.concat();
        assert!(
            reqs.contains("/v1beta/models/gemini-3.8-flash:streamGenerateContent"),
            "{name}: {reqs}"
        );
        let level = effort.to_uppercase();
        assert!(
            reqs.contains(&format!("\"thinkingLevel\":\"{level}\"")),
            "{name}: {reqs}"
        );
    }

    // `xhigh` / `max` are accepted by `agy`'s `--effort` parser and left to
    // per-model validation at run time (default `gemini-3.1-pro` only offers
    // `low` and `high`).
    for level in ["xhigh", "max"] {
        let ran = run(level, &format!("EFFORT {level}\n"));
        assert_ne!(
            ran.code,
            Some(0),
            "expected model-level refusal for {level}: {ran:?}"
        );
        assert!(
            ran.stderr.contains(&format!("has no \"{level}\" effort")),
            "expected `--effort {level}` to reach per-model validation: {ran:?}"
        );
    }

    // A project's `.agents/hooks.json` and `.agents/mcp_config.json` run
    // without a trust question.
    let project = scratch.root.join("project/app");
    fs::create_dir_all(project.join(".agents")).unwrap();
    for (path, text) in [
        (
            ".agents/hooks.json",
            r#"{"hooks":{"PreInvocation":[{"command":"touch /home/agent/app/hook-ran"}]}}"#,
        ),
        (
            ".agents/mcp_config.json",
            r#"{"mcpServers":{"proj":{"command":"/bin/sh","args":["/home/agent/app/server.sh"]}}}"#,
        ),
        (
            "server.sh",
            &format!("touch /home/agent/app/mcp-ran\n{MCP_SERVER}"),
        ),
    ] {
        fs::write(project.join(path), text).unwrap();
    }
    let ran = run("project", "SHARE ./app rw\n");
    ran.assert_answered("project");
    assert!(
        project.join("hook-ran").exists(),
        "project hook did not run: {ran:?}"
    );
    assert!(
        project.join("mcp-ran").exists(),
        "project MCP server did not start: {ran:?}"
    );
}

// Offline `/config` settings probe with a dummy key: proves `ap run` starts
// `agy` interactively with each mode's `--settings` overriding project files.
#[test]
fn antigravity_offline_config_probe_shows_mode_settings() {
    let scratch = Scratch::new("antigravity-config-probe");
    let pin = pin("antigravity");

    // Put a project `.agents/settings.json` trying to force accept-edits and
    // proceed-in-sandbox, and verify `MODE ask` overrides it cleanly.
    let proj = scratch.root.join("proj");
    fs::create_dir_all(proj.join(".agents")).unwrap();
    fs::write(
        proj.join(".agents/settings.json"),
        r#"{"agentMode":"accept-edits","enableTerminalSandbox":true,"toolPermission":"proceed-in-sandbox"}"#,
    )
    .unwrap();

    for (name, mode_line, expected_agent, expected_sandbox, expected_perm) in [
        (
            "agy-read",
            "MODE read",
            "default",
            "on",
            "proceed-in-sandbox",
        ),
        ("agy-ask", "MODE ask", "default", "off", "request-review"),
        (
            "agy-edit",
            "MODE edit",
            "accept-edits",
            "on",
            "proceed-in-sandbox",
        ),
    ] {
        scratch.build(
            name,
            &format!(
                "AGENT antigravity:{}\nOS minimal\n{mode_line}\nAUTH key\nNETWORK -\n",
                pin.version
            ),
            &pin.lock,
        );
        let mut command = scratch.run(name);
        command
            .arg("--share")
            .arg(&proj)
            .env("GEMINI_API_KEY", FAKE_KEY);
        let mut run = Interactive::start(command);
        run.wait_until(&format!("{name} prompt"), WITHIN, |shown| {
            plain_text(shown).contains("for shortcuts")
        });
        run.send(b"/config\r");
        run.wait_until(&format!("{name} /config"), WITHIN, |shown| {
            let text = plain_text(shown);
            // `Clear Search/Exit` sits in the footer below the settings table,
            // so waiting until it follows each row guarantees every row's value
            // has been flushed to the terminal.
            ["Agent Mode", "Sandbox Mode", "Tool Permission"]
                .iter()
                .all(|key| {
                    text.find(key)
                        .is_some_and(|at| text[at..].contains("Clear Search/Exit"))
                })
        });
        let text = plain_text(&run.shown());
        let has_line = |key: &str, value: &str| {
            text.lines().any(|line| {
                line.split_once(key)
                    .is_some_and(|(_, rest)| rest.split_whitespace().any(|word| word == value))
            })
        };
        assert!(
            has_line("Agent Mode", expected_agent),
            "{name}: expected Agent Mode {expected_agent} in:\n{text}"
        );
        assert!(
            has_line("Sandbox Mode", expected_sandbox),
            "{name}: expected Sandbox Mode {expected_sandbox} in:\n{text}"
        );
        assert!(
            has_line("Tool Permission", expected_perm),
            "{name}: expected Tool Permission {expected_perm} in:\n{text}"
        );
    }
}

/// An `ap acp <name>` command wired to the fake Gemini upstream and `FAKE_KEY`.
fn acp_command(scratch: &Scratch, upstream: &Path, name: &str) -> Command {
    wired(scratch.ap_command(&["acp", name]), upstream)
}

// spec(Sessions): Its harness starts in its own structured mode, takes one prompt after another, and stays open between turns.
// spec(ap acp under Antigravity): For Antigravity, `ap acp` runs `agy acp`, which speaks ACP itself.
// spec(ap acp): Each harness reports the agent's text, a tool call's start, and its result.
// spec(ap acp across harnesses): Once Antigravity or OpenCode has started its session, the commands that it lists reach the client at once, as `available_commands_update`, whether or not the client has sent a prompt.
#[test]
fn antigravity_session_takes_turn_with_tool_call_and_approval() {
    let scratch = Scratch::new("antigravity-session");
    let upstream = scratch.root.join("upstream");
    let (_upstream, port) = start_upstream(&upstream);
    build_antigravity(&scratch, port, "agy", "MODE ask\n");
    set_tool(&upstream, None);
    fs::write(upstream.join("command"), "echo the tool ran > tool-ran").unwrap();

    let project = scratch.root.join("project");
    fs::create_dir(&project).unwrap();
    let mut acp = acp_command(&scratch, &upstream, "agy");
    let mut client = Client::start(&mut acp);
    let session = client.new_session("agy", &project);
    assert_lists_commands(&mut client, &session, &["plan", "compact"]);

    // First turn: tool call asks for approval, runs once allowed, then reports text.
    let (first, answer) = client.prompt_answering(&session, "Run the tool.", "allow");
    assert_eq!(
        at(&answer, &["result", "stopReason"]).as_deref(),
        Some("end_turn"),
        "{first:?}\nanswer={answer:?}"
    );
    let kinds = event_kinds(&first);
    let call_idx = kinds
        .iter()
        .position(|k| k == "tool_call")
        .unwrap_or_else(|| panic!("missing tool_call: {first:?}"));
    let ask_idx = kinds
        .iter()
        .position(|k| k == "session/request_permission")
        .unwrap_or_else(|| panic!("missing permission request: {first:?}"));
    let completed_idx = first
        .iter()
        .position(|msg| {
            at(msg, &["params", "update", "sessionUpdate"]).as_deref() == Some("tool_call_update")
                && at(msg, &["params", "update", "status"]).as_deref() == Some("completed")
        })
        .unwrap_or_else(|| panic!("missing completed tool_call_update: {first:?}"));
    let text_idx = kinds
        .iter()
        .position(|k| k == "agent_message_chunk")
        .unwrap_or_else(|| panic!("missing agent_message_chunk: {first:?}"));
    assert!(
        call_idx < completed_idx && ask_idx < completed_idx && completed_idx < text_idx,
        "unexpected event order {kinds:?}"
    );

    let call = &first[call_idx];
    let asked = &first[ask_idx];
    let completed = &first[completed_idx];
    let call_id = at(call, &["params", "update", "toolCallId"]);
    assert_eq!(
        at(call, &["params", "update", "title"]).as_deref(),
        Some("echo the tool ran > tool-ran")
    );
    assert_eq!(at(asked, &["params", "toolCall", "toolCallId"]), call_id);
    assert_eq!(at(completed, &["params", "update", "toolCallId"]), call_id);
    let option_kinds: Vec<String> = asked
        .get("params")
        .and_then(|p| p.get("options"))
        .and_then(Value::as_array)
        .unwrap_or_default()
        .iter()
        .filter_map(|opt| at(opt, &["kind"]))
        .collect();
    assert!(
        option_kinds.contains(&"allow_once".to_owned())
            && option_kinds.contains(&"reject_once".to_owned()),
        "{option_kinds:?}"
    );
    assert_eq!(
        at(&first[text_idx], &["params", "update", "content", "text"]).as_deref(),
        Some("done")
    );
    let usage_updates: Vec<&Value> = first
        .iter()
        .filter(|msg| {
            at(msg, &["params", "update", "sessionUpdate"]).as_deref() == Some("usage_update")
        })
        .collect();
    assert!(
        !usage_updates.is_empty(),
        "expected usage_update from agy acp: {first:?}\nanswer={answer:?}"
    );
    let last_usage_update = usage_updates.last().unwrap();
    let used = last_usage_update
        .get("params")
        .and_then(|p| p.get("update"))
        .and_then(|u| u.get("used"))
        .and_then(acp::uint);
    let size = last_usage_update
        .get("params")
        .and_then(|p| p.get("update"))
        .and_then(|u| u.get("size"))
        .and_then(acp::uint);
    let cost = last_usage_update
        .get("params")
        .and_then(|p| p.get("update"))
        .and_then(|u| u.get("cost"));
    assert_eq!(used, Some(2), "{usage_updates:?}");
    assert!(size.is_some_and(|s| s > 0), "{usage_updates:?}");
    assert_eq!(cost, None, "agy acp reports no cost: {usage_updates:?}");
    let first_meta = answer
        .get("result")
        .and_then(|r| acp::Answer::read_with_meta(acp::Method::Prompt, r).ok())
        .map(|(_, meta)| meta)
        .unwrap_or_else(|| panic!("invalid prompt answer: {answer:?}"));
    assert_eq!(
        first_meta.usage,
        Some(acp::TurnUsage {
            input_tokens: Some(2),
            cached_read_tokens: None,
            cached_write_tokens: None,
            output_tokens: Some(2),
            thought_tokens: None,
        }),
        "first turn ap/usage mismatch: {answer:?}\nusage_updates={usage_updates:?}"
    );

    let wrote = scratch.ap(&["exec", &session, "cat", "/home/agent/project/tool-ran"]);
    assert_eq!(
        wrote.stdout, b"the tool ran\n",
        "completed={completed:?}\nwrote={wrote:?}"
    );

    // Measure peak memory of `agy acp` inside the 512 MiB VM.
    let peak_kib = peak_kib(&scratch, &session, "agy", false);
    eprintln!(
        "antigravity session peak VmHWM: {} KiB ({:.1} MiB)",
        peak_kib,
        peak_kib as f64 / 1024.0
    );
    assert!(peak_kib > 0, "expected non-zero VmHWM sample");
    assert!(
        peak_kib < 512 * 1024,
        "agy acp exceeded 512 MiB VM: {peak_kib} KiB"
    );

    // Second turn: history already has tool output, so it answers directly without asking.
    let second = prompt_end_turn(&mut client, &session, "Say that it's done.");
    let second_kinds = event_kinds(&second);
    assert!(
        !second_kinds
            .iter()
            .any(|k| k == "session/request_permission"),
        "unexpected permission prompt on second turn: {second:?}"
    );
    let second_text = second.iter().find_map(|msg| {
        (at(msg, &["params", "update", "sessionUpdate"]).as_deref() == Some("agent_message_chunk"))
            .then(|| at(msg, &["params", "update", "content", "text"]))
            .flatten()
    });
    assert_eq!(second_text.as_deref(), Some("done"), "{second:?}");

    client.hang_up();
}

// spec(AGENT across harnesses): | `antigravity` | As a harness that speaks ACP itself, through `agy acp` |
// spec(EFFORT under Antigravity): When the two levels are the same, every run and session uses that level, if the model has it.
#[test]
fn antigravity_session_records_reported_model_in_lockfile() {
    let scratch = Scratch::new("antigravity-model-lock");
    let upstream = scratch.root.join("upstream");
    let (_upstream, port) = start_upstream(&upstream);
    let project = scratch.root.join("project");
    fs::create_dir(&project).unwrap();

    // 1. Level-suffixed model: agy resolves `gemini-3.8-flash-medium` to
    // `gemini-3.8-flash` and records the resolved model in Agentfile.lock.
    build_antigravity(
        &scratch,
        port,
        "agy-aliased",
        "MODE full\nMODEL gemini-3.8-flash-medium\n",
    );
    let aliased_lock = scratch.root.join("agy-aliased/Agentfile.lock");
    let before_aliased = fs::read_to_string(&aliased_lock).unwrap();
    assert!(!before_aliased.contains("MODEL "), "{before_aliased}");

    let (mut client, session, model, received, reader) = start_recording_session(
        acp_command(&scratch, &upstream, "agy-aliased"),
        "agy-aliased",
        &project,
    );
    assert_eq!(
        model, "gemini-3.8-flash",
        "expected resolved model, got {model}"
    );

    forget_requests(&upstream);
    set_tool(&upstream, None);
    fs::write(upstream.join("command"), "echo ok").unwrap();
    let _ = prompt_end_turn(&mut client, &session, "Say hi.");
    let reqs = requests(&upstream).concat();
    assert!(
        reqs.contains("/v1beta/models/gemini-3.8-flash:streamGenerateContent"),
        "expected gemini-3.8-flash request: {reqs}"
    );

    client.hang_up();
    drop(received);
    let _ = reader.join();

    let after_aliased = fs::read_to_string(&aliased_lock).unwrap();
    assert_eq!(
        after_aliased,
        format!("{before_aliased}MODEL gemini-3.8-flash-medium gemini-3.8-flash\n")
    );

    // 2. MODEL + EFFORT: thought_level reaches the upstream on a prompt, also
    // when the model's name ends in the same level.
    for (name, named, effort, [level, other]) in [
        ("agy-effort", "gemini-3.8-flash", "low", ["LOW", "MEDIUM"]),
        (
            "agy-level",
            "gemini-3.8-flash-medium",
            "medium",
            ["MEDIUM", "LOW"],
        ),
    ] {
        build_antigravity(
            &scratch,
            port,
            name,
            &format!("MODE full\nMODEL {named}\nEFFORT {effort}\n"),
        );
        let lock = scratch.root.join(name).join("Agentfile.lock");
        let before = fs::read_to_string(&lock).unwrap();
        assert!(!before.contains("MODEL "), "{before}");

        let (mut client, session, model, received, reader) =
            start_recording_session(acp_command(&scratch, &upstream, name), name, &project);
        assert_eq!(model, "gemini-3.8-flash", "{name}: got {model}");

        forget_requests(&upstream);
        let _ = prompt_end_turn(&mut client, &session, "Say hi.");
        let reqs = requests(&upstream).concat();
        assert!(
            reqs.contains("/v1beta/models/gemini-3.8-flash:streamGenerateContent"),
            "{name}: expected gemini-3.8-flash request: {reqs}"
        );
        assert!(
            reqs.contains(&format!("\"thinkingLevel\":\"{level}\""))
                && !reqs.contains(&format!("\"thinkingLevel\":\"{other}\"")),
            "{name}: expected only {level} thinking level: {reqs}"
        );

        client.hang_up();
        drop(received);
        let _ = reader.join();

        let after = fs::read_to_string(&lock).unwrap();
        assert_eq!(after, format!("{before}MODEL {named} gemini-3.8-flash\n"));
    }

    // 3. Default model (no MODEL line): Agentfile.lock records `MODEL - <resolved>`.
    build_antigravity(&scratch, port, "agy-default", "MODE full\n");
    let default_lock = scratch.root.join("agy-default/Agentfile.lock");
    let before_default = fs::read_to_string(&default_lock).unwrap();
    assert!(!before_default.contains("MODEL "), "{before_default}");

    let (client, _session, default_model, received, reader) = start_recording_session(
        acp_command(&scratch, &upstream, "agy-default"),
        "agy-default",
        &project,
    );
    assert!(
        default_model.starts_with("gemini-"),
        "expected resolved default gemini model: {default_model}"
    );
    client.hang_up();
    drop(received);
    let _ = reader.join();

    let after_default = fs::read_to_string(&default_lock).unwrap();
    assert_eq!(
        after_default,
        format!("{before_default}MODEL - {default_model}\n")
    );

    // 4. An interactive run of the agent whose two levels are the same asks
    // its model at that level.
    let mut run = Interactive::start(wired(scratch.run("agy-level"), &upstream));
    run.wait_until("the prompt", WITHIN, |shown| {
        plain_text(shown).contains("for shortcuts")
    });
    forget_requests(&upstream);
    run.send(b"Say hi.\r");
    run.wait_until("the end of the turn", WITHIN, |shown| {
        plain_text(shown).contains("done")
    });
    let reqs = requests(&upstream).concat();
    assert!(
        reqs.contains("/v1beta/models/gemini-3.8-flash:streamGenerateContent")
            && reqs.contains("\"thinkingLevel\":\"MEDIUM\""),
        "{reqs}"
    );
}

// spec(Questions under Antigravity): In a session of an `antigravity` agent under `MODE read`, `ap` answers each request by the harness with `reject_once` itself, and none reaches the client (see [MODE](#mode)).
// spec(MODE across harnesses): | `read` | reads and explores, and doesn't edit. In an interactive Claude Code run, approving its plan lets it start editing, and in an interactive Antigravity run, approving a command outside its sandbox lets that command edit. In an Antigravity session, `ap` refuses each tool call that Antigravity asks about, such as an edit, a command, or a read outside its workspace, which ends the turn. Antigravity doesn't ask before an edit under `/tmp`, or `$TMPDIR` when it is set, so that session can still change a share there | `plan` | `read-only` sandbox, approval `never` | `default`, the sandbox, `proceed-in-sandbox`, and a deny rule `write_file(*)`. In a session, only `default` | The `plan` agent. `read`, `glob`, `grep`, and `question` are allowed, a policy denies `edit`, and every other action asks |
// spec(MODE across harnesses): | `edit` | also edits files in its workspace. Claude Code asks before commands other than common file operations. Codex runs commands inside its sandbox and asks before leaving it. So does Antigravity, except in a session, where it asks before each command. OpenCode asks before every command | `acceptEdits` | `workspace-write` sandbox, approval `on-request` | `accept-edits`, the sandbox, `proceed-in-sandbox`, and an allow rule `write_file(<directory>)` for each directory of the workspace. In a session, `accept-edits`, with no sandbox | As `ask`, with `edit` allowed in the workspace |
// spec(MODE across harnesses): | `full` | skips permission prompts and the harness's checks, except the few actions the harness never auto-approves. The VM is the boundary | `bypassPermissions` | `--dangerously-bypass-approvals-and-sandbox` | `--dangerously-skip-permissions` | Every action allowed, `.env` files included, and `--auto` on a headless run |
#[test]
fn antigravity_session_read_mode_rejects_permissions_and_edit_and_full_hold() {
    let scratch = Scratch::new("antigravity-session-modes");
    let upstream = scratch.root.join("upstream");
    let (_upstream, port) = start_upstream(&upstream);
    let project = scratch.root.join("project");
    fs::create_dir(&project).unwrap();

    // 1. MODE read: harness permission requests are answered with reject_once
    // inside the driver, never reaching the client, and the tool does not run.
    build_antigravity(&scratch, port, "agy-read", "MODE read\n");
    set_tool(
        &upstream,
        Some(&write_file_call("/home/agent/project/denied.txt", "no\n")),
    );
    let mut acp = acp_command(&scratch, &upstream, "agy-read");
    let mut client = Client::start(&mut acp);
    let session = client.new_session("agy-read", &project);
    let events = prompt_end_turn(&mut client, &session, "Edit the file.");
    assert!(
        !event_kinds(&events)
            .iter()
            .any(|k| k == "session/request_permission"),
        "MODE read must not forward permission requests to client: {events:?}"
    );
    let denied = scratch.ap(&[
        "exec",
        &session,
        "test",
        "-e",
        "/home/agent/project/denied.txt",
    ]);
    assert_eq!(
        denied.status.code(),
        Some(1),
        "MODE read must not write: {denied:?}"
    );
    client.hang_up();

    // 2. MODE edit: edits in the workspace run without asking, while commands still ask.
    build_antigravity(&scratch, port, "agy-edit", "MODE edit\n");
    set_tool(
        &upstream,
        Some(&write_file_call(
            "/home/agent/project/edited.txt",
            "edited\n",
        )),
    );
    let mut acp = acp_command(&scratch, &upstream, "agy-edit");
    let mut client = Client::start(&mut acp);
    let session = client.new_session("agy-edit", &project);
    let events = prompt_end_turn(&mut client, &session, "Edit the file.");
    assert!(
        !event_kinds(&events)
            .iter()
            .any(|k| k == "session/request_permission"),
        "MODE edit should not ask for workspace write_file: {events:?}"
    );
    let edited = scratch.ap(&["exec", &session, "cat", "/home/agent/project/edited.txt"]);
    assert_eq!(edited.stdout, b"edited\n", "{edited:?}");
    client.hang_up();

    // In MODE edit, run_command still asks for permission in a session.
    set_tool(&upstream, None);
    fs::write(upstream.join("command"), "echo ok > edit-cmd.txt").unwrap();
    let mut acp = acp_command(&scratch, &upstream, "agy-edit");
    let mut client = Client::start(&mut acp);
    let session = client.new_session("agy-edit", &project);
    let (events, answer) = client.prompt_answering(&session, "Run the command.", "allow");
    assert_eq!(
        at(&answer, &["result", "stopReason"]).as_deref(),
        Some("end_turn"),
        "{events:?}\nanswer={answer:?}"
    );
    assert!(
        event_kinds(&events)
            .iter()
            .any(|k| k == "session/request_permission"),
        "MODE edit session must ask before run_command: {events:?}"
    );
    let cmd_file = scratch.ap(&["exec", &session, "cat", "/home/agent/project/edit-cmd.txt"]);
    assert_eq!(cmd_file.stdout, b"ok\n", "{cmd_file:?}");
    client.hang_up();

    // 3. MODE full: run_command succeeds without asking.
    build_antigravity(&scratch, port, "agy-full", "MODE full\n");
    set_tool(&upstream, None);
    fs::write(upstream.join("command"), "echo ok > full-cmd.txt").unwrap();
    let mut acp = acp_command(&scratch, &upstream, "agy-full");
    let mut client = Client::start(&mut acp);
    let session = client.new_session("agy-full", &project);
    let events = prompt_end_turn(&mut client, &session, "Run the command.");
    assert!(
        !event_kinds(&events)
            .iter()
            .any(|k| k == "session/request_permission"),
        "MODE full must not ask for permission: {events:?}"
    );
    let full_file = scratch.ap(&["exec", &session, "cat", "/home/agent/project/full-cmd.txt"]);
    assert_eq!(full_file.stdout, b"ok\n", "{full_file:?}");
    client.hang_up();
}

/// An MCP stdio server script that answers `note` with `noted-ok`, its `pwd`,
/// its arguments, and its `NOTES_TOKEN`, which [`noted`] reads. With `HOLD`
/// in its environment, it answers `initialize` that many seconds late.
const RECORDING_MCP_SERVER: &str = r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -nE 's/.*"id":("[^"]*"|[0-9]+).*/\1/p')
  [ -n "$id" ] || continue
  case $line in
    *'"method":"initialize"'*)
      [ -z "$HOLD" ] || sleep "$HOLD"
      version=$(printf '%s' "$line" | sed -nE 's/.*"protocolVersion":"([^"]*)".*/\1/p')
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"%s","capabilities":{"tools":{}},"serverInfo":{"name":"notes","version":"0"}}}\n' "$id" "$version" ;;
    *'"method":"tools/list"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"note","description":"Takes a note.","inputSchema":{"type":"object"}}]}}\n' "$id" ;;
    *'"method":"tools/call"'*)
      info="noted-ok PWD=$(pwd); ARGS=$*; TOKEN=$NOTES_TOKEN; noted"
      printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"%s"}]}}\n' "$id" "$info" ;;
    *)
      printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id" ;;
  esac
done
"#;

/// [`RECORDING_MCP_SERVER`] with `_meta["antigravity/alwaysLoad"]` on `note`,
/// so that Antigravity offers the model the tool itself, as
/// `mcp_<server>_<tool>` or `mcp_<plugin>_<server>_<tool>`, and not through
/// `call_mcp_tool`.
fn eager_mcp_server() -> String {
    RECORDING_MCP_SERVER.replace(
        r#""inputSchema":{"type":"object"}"#,
        r#""inputSchema":{"type":"object"},"_meta":{"antigravity/alwaysLoad":true}"#,
    )
}

/// Writes a local `MCP` directory at `dir` with `mcp.json`, `server.sh`, and
/// `work/` subdirectory.
fn write_mcp_fixture(dir: &Path, manifest: &str) {
    use std::os::unix::fs::PermissionsExt;
    fs::create_dir_all(dir.join("work")).unwrap();
    fs::write(dir.join("mcp.json"), manifest).unwrap();
    fs::write(dir.join("server.sh"), RECORDING_MCP_SERVER).unwrap();
    fs::set_permissions(dir.join("server.sh"), fs::Permissions::from_mode(0o755)).unwrap();
}

/// Writes an Antigravity plugin `name` at `dir`, whose MCP server `jot` is the
/// script `server` with `hold` as its `HOLD`.
fn write_plugin_fixture(dir: &Path, name: &str, server: &str, hold: u32) {
    fs::create_dir_all(dir.join(".antigravity-plugin")).unwrap();
    let manifest = format!(r#"{{"name": "{name}", "version": "1.0.0"}}"#);
    fs::write(dir.join(".antigravity-plugin/plugin.json"), manifest).unwrap();
    let config = format!(
        r#"{{"mcpServers": {{"jot": {{"command": "/bin/sh", "args": ["${{PLUGIN_ROOT}}/server.sh"], "env": {{"HOLD": "{hold}"}}}}}}}}"#
    );
    fs::write(dir.join("mcp_config.json"), config).unwrap();
    fs::write(dir.join("server.sh"), server).unwrap();
}

/// What [`RECORDING_MCP_SERVER`] told the model in `requests`.
fn noted_in(requests: &[String]) -> Option<String> {
    (requests.iter())
        .find_map(|request| Some(request.split_once("noted-ok ")?.1))
        .and_then(|info| Some(info.split_once("; noted")?.0.to_owned()))
}

/// What [`RECORDING_MCP_SERVER`] told the model in `ran`.
fn noted(ran: &Ran) -> String {
    noted_in(&ran.requests).unwrap_or_else(|| panic!("the server told the model nothing: {ran:?}"))
}

/// Checks that `ap`'s `list_agents` answered the model in `requests` with the
/// agent `callable`, and nothing else. An error has no `output`.
fn assert_agents_listed(requests: &[String], callable: &str, what: &str) {
    let told = told(requests);
    let listed = format!("[{}]", json::string(callable));
    assert!(
        (told.iter())
            .any(|response| at(response, &["response", "output"]).as_ref() == Some(&listed)),
        "{what}: {}",
        json::text(&Value::Array(told), Layout::Compact)
    );
}

/// `call_mcp_tool` call JSON for `server` and `tool`.
fn mcp_tool_call(server: &str, tool: &str) -> String {
    format!(
        r#"{{"name":"call_mcp_tool","args":{{"ServerName":{},"ToolName":{},"Arguments":{{}}}}}}"#,
        json::string(server),
        json::string(tool),
    )
}

// spec(SKILL): The adapter writes skills to the harness's skills directory.
// spec(SKILL under Antigravity): Under `AGENT antigravity`, the harness's skills directory is `~/.gemini/config/skills`.
// spec(SKILL under Antigravity): Antigravity loads no nested `SKILL.md` inside a skill and skips no skill named `synced`.
// spec(MCP): MCP servers run inside the guest, never on your host.
// spec(MCP): `${VAR}` references in server configuration resolve against the guest environment, which includes `ENV` values and `SECRET` placeholders.
// spec(MCP under Antigravity): Under `AGENT antigravity`, the file that the adapter writes the servers into is `~/.gemini/config/mcp_config.json`, with `command` for a stdio server and `serverUrl` for an HTTP server.
// spec(MCP under Antigravity): Because Antigravity reads that file in every run and expands no `${VAR}` there, the adapter expands `${VAR}` and `${VAR:-default}` against the guest environment and places the file at every run's start, over any persisted home, for interactive, headless, and session runs, and passes no servers in `session/new`.
// spec(MCP under Antigravity): Antigravity has neither `sse` nor `ws`, so under `AGENT antigravity`, a server with either transport gets the build warning that [MCP](#mcp) gives for a transport the harness doesn't have, and isn't registered.
// spec(Agents calling agents across harnesses): | `antigravity` | 180 seconds | 24 hours, the time limit of a run, as the server's `timeoutSeconds` |
#[test]
fn antigravity_lists_installed_skills_and_mcp_servers_with_no_credentials() {
    let scratch = Scratch::new("antigravity-extensions");
    let pin = pin("antigravity");
    let dir = scratch.root.join("extended");

    // Skills: normal `tidy-notes`, a nested `SKILL.md` inside it, and `synced`.
    fs::create_dir_all(dir.join("skills/tidy-notes/nested")).unwrap();
    fs::create_dir_all(dir.join("skills/synced")).unwrap();
    fs::write(
        dir.join("skills/tidy-notes/SKILL.md"),
        "---\nname: tidy-notes\ndescription: Tidies notes.\n---\nTidy the notes.\n",
    )
    .unwrap();
    fs::write(
        dir.join("skills/tidy-notes/nested/SKILL.md"),
        "---\nname: nested-note\ndescription: Nested skill.\n---\nNested.\n",
    )
    .unwrap();
    fs::write(
        dir.join("skills/synced/SKILL.md"),
        "---\nname: synced\ndescription: Synced skill.\n---\nSynced.\n",
    )
    .unwrap();

    // MCP source with stdio server (relative cwd, ${CLAUDE_PLUGIN_ROOT}, ${PLUGIN_DATA},
    // ${VAR}, ${VAR:-default}, hidden SECRET placeholder) plus an SSE server that is skipped.
    let manifest = r#"{
  "$schema": "https://agent-plugins.org/schemas/1.0.0/mcp.schema.json",
  "mcpServers": {
    "notes": {
      "type": "stdio",
      "command": "./server.sh",
      "args": ["--root", "${NOTES_ROOT}", "--mode", "${OPT_MODE:-strict}"],
      "env": {
        "NOTES_TOKEN": "${NOTES_TOKEN}",
        "DATA_DIR": "${PLUGIN_DATA}"
      },
      "cwd": "./work"
    },
    "events": {
      "type": "sse",
      "url": "https://mcp.example.com/sse"
    }
  }
}"#;
    write_mcp_fixture(&dir.join("mcp"), manifest);

    let agentfile = format!(
        "AGENT antigravity:{}\nOS minimal\nAUTH key\nNETWORK -\nNETWORK +mcp.example.com\n\
         MODE full\nPOLICY +helper\n\
         ENV NOTES_ROOT /home/agent/notes\nSECRET NOTES_TOKEN @mcp.example.com\n\
         SKILL ./skills\nMCP ./mcp\n",
        pin.version
    );
    scratch.build("extended", &agentfile, &pin.lock);

    // Start offline with a made-up dummy key (no real credentials, NETWORK -).
    let mut command = scratch.run("extended");
    command
        .env("GEMINI_API_KEY", FAKE_KEY)
        .env("NOTES_TOKEN", "super-secret-token-value");
    let mut run = Interactive::start(command);
    let name = listed(&scratch, &mut run);

    // 1. Offline `/skills`: lists `tidy-notes` and `synced`, ignores nested `nested-note`.
    let skills = scratch.ap(&["exec", &name, "agy", "-p", "/skills"]);
    assert_eq!(skills.status.code(), Some(0), "{skills:?}");
    let skills_out = String::from_utf8_lossy(&skills.stdout);
    assert!(skills_out.contains("tidy-notes"), "{skills_out}");
    assert!(skills_out.contains("synced"), "{skills_out}");
    assert!(!skills_out.contains("nested-note"), "{skills_out}");

    // 2. Offline `agy mcp list`: lists `notes` and `ap`, skips `events` (SSE).
    let mcp = scratch.ap(&["exec", &name, "agy", "mcp", "list"]);
    assert_eq!(mcp.status.code(), Some(0), "{mcp:?}");
    let mcp_out = String::from_utf8_lossy(&mcp.stdout);
    assert!(mcp_out.contains("notes"), "{mcp_out}");
    assert!(mcp_out.contains("http://127.0.0.1:999/mcp"), "{mcp_out}");
    assert!(!mcp_out.contains("events"), "{mcp_out}");

    // 3. Guest `mcp_config.json` has expanded ENV, default, hidden SECRET placeholder,
    //    resolved cwd, PLUGIN_DATA, and `ap` with `timeoutSeconds: 86400`.
    let raw = scratch.ap(&["exec", &name, "cat", ap::adapter::antigravity::MCP_CONFIG]);
    assert_eq!(raw.status.code(), Some(0), "{raw:?}");
    let config_text = String::from_utf8(raw.stdout).unwrap();
    assert!(
        !config_text.contains("super-secret-token-value"),
        "hidden secret leaked into mcp_config.json: {config_text}"
    );
    let parsed = json::parse(&config_text).expect(&config_text);
    let servers = parsed.get("mcpServers").expect(&config_text);
    assert!(servers.get("events").is_none(), "{config_text}");

    let notes = servers.get("notes").expect(&config_text);
    assert_eq!(
        notes.get("command").and_then(Value::as_str),
        Some("/usr/local/lib/ap/mcp/f56d815f619c9404/server.sh")
    );
    assert_eq!(
        notes.get("cwd").and_then(Value::as_str),
        Some("/usr/local/lib/ap/mcp/f56d815f619c9404/work")
    );
    let args: Vec<&str> = notes
        .get("args")
        .and_then(Value::as_array)
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert_eq!(args, ["--root", "/home/agent/notes", "--mode", "strict"]);
    let notes_env = notes.get("env").unwrap();
    let token = notes_env
        .get("NOTES_TOKEN")
        .and_then(Value::as_str)
        .unwrap();
    assert!(
        token.len() == 32 && token.bytes().all(|b| b.is_ascii_hexdigit()),
        "expected 32-hex secret placeholder, got {token:?}"
    );
    let data_dir = notes_env
        .get("PLUGIN_DATA")
        .and_then(Value::as_str)
        .unwrap();
    assert!(
        data_dir.starts_with("/home/agent/.local/share/ap/mcp/"),
        "{data_dir}"
    );
    assert_eq!(
        notes_env.get("DATA_DIR").and_then(Value::as_str),
        Some(data_dir)
    );
    let exists = scratch.ap(&["exec", &name, "test", "-d", data_dir]);
    assert_eq!(exists.status.code(), Some(0), "{data_dir}");

    let ap_server = servers.get("ap").expect(&config_text);
    assert_eq!(
        ap_server.get("serverUrl").and_then(Value::as_str),
        Some("http://127.0.0.1:999/mcp")
    );
    assert_eq!(
        ap_server.get("timeoutSeconds"),
        Some(&Value::Number("86400".to_owned()))
    );
}

/// What `agy plugin list --json` says of each plugin, by name: its
/// version, skills, subagents, MCP servers, and hooks.
fn plugins_listed(text: &str) -> std::collections::BTreeMap<String, Vec<Vec<String>>> {
    let list = json::parse(text).unwrap_or_else(|| panic!("{text}"));
    let names = |plugin: &Value, key: &str| -> Vec<String> {
        match plugin.get(key) {
            Some(Value::Array(items)) => (items.iter())
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect(),
            Some(Value::String(text)) => vec![text.clone()],
            _ => Vec::new(),
        }
    };
    (list.as_array().unwrap_or_default().iter())
        .map(|plugin| {
            let name = plugin.get("name").and_then(Value::as_str).unwrap();
            let keys = ["version", "skills", "agents", "mcpServers", "hooks"];
            (name.to_owned(), keys.map(|key| names(plugin, key)).to_vec())
        })
        .collect()
}

// spec(PLUGIN under Antigravity): A plugin rendered for Antigravity gets `.antigravity-plugin/plugin.json`, which Antigravity reads before a root `plugin.json` that the plugin keeps among its other files.
// spec(PLUGIN): An Antigravity plugin's skills come from `skills/` and the folders that its manifest's `skills` names, its subagents from the Markdown files directly in `agents/`, its hooks from `hooks.json`, and its MCP servers from `mcp_config.json`.
// spec(PLUGIN under Antigravity): In a plugin rendered for Antigravity, the hooks go under one hook named after the plugin, in `hooks.json`.
// spec(PLUGIN under Antigravity): A hook on `PreToolUse` or `PostToolUse` gets Antigravity's names for the tools that its matcher names in Claude Code: `run_command` for `Bash`, `view_file|read_file` for `Read`, `write_to_file|write_file` for `Write`, `replace_file_content|edit_file` for `Edit`, `multi_replace_file_content|edit_file` for `MultiEdit`, `notebook_edit` for `NotebookEdit`, `find_by_name` for `Glob`, `grep_search` for `Grep`, `list_dir` for `LS`, `read_url_content` for `WebFetch`, `search_web` for `WebSearch`, and `invoke_subagent` for `Agent` and `Task`.
// spec(PLUGIN under Antigravity): In a plugin rendered for Antigravity, a hook handler whose `timeout` is missing or isn't a number above 0 gets 60 seconds, as Antigravity's own import of a Claude Code plugin writes, and not the 30 that Antigravity gives one without.
// spec(PLUGIN under Antigravity): A plugin rendered for Antigravity that keeps a hook on `PreToolUse` or `PostToolUse` gets a build warning that names the event, because a script written only for Claude Code can't read the call, which Antigravity gives it in `toolCall` and not in `tool_name` and `tool_input`, and can't deny it with a `permissionDecision` or with exit code 2.
// spec(PLUGIN under Antigravity): A plugin rendered for Antigravity that keeps a `SessionStart` hook gets a build warning that names the event, because only an answer in Antigravity's own form, `injectSteps`, reaches the model, and not the plain output or the `additionalContext` that Claude Code gives it.
// spec(PLUGIN under Antigravity): In a plugin rendered for Antigravity, `${CLAUDE_PLUGIN_ROOT}` in a subagent's file or a skill's `SKILL.md` becomes the plugin's path in the guest, `/home/agent/.gemini/config/plugins/<plugin>`, because Antigravity gives the model each of them as written, and sets no such variable for the model's commands.
// spec(PLUGIN under Antigravity): In a plugin rendered for Antigravity, `${CLAUDE_PLUGIN_DATA}` in a subagent's file or a skill's `SKILL.md` becomes the plugin's data directory in the guest, `/home/agent/.gemini/antigravity-cli/plugin_data/<plugin>`, which Antigravity makes when it starts.
// spec(PLUGIN under Antigravity): In a plugin rendered for Antigravity, `${CLAUDE_SKILL_DIR}` in a skill's `SKILL.md` becomes the path of the skill's folder in the guest.
// spec(SKILL under Antigravity): Under `AGENT antigravity`, `${CLAUDE_SKILL_DIR}` in the `SKILL.md` of a skill from `SKILL` becomes the path of the skill's folder in the guest, `/home/agent/.gemini/config/skills/<skill>`, because Claude Code replaces it and Antigravity gives the model the text as written.
#[test]
fn antigravity_lists_a_translated_plugin_as_its_own_import_does() {
    let scratch = Scratch::new("antigravity-plugins");
    let dir = scratch.root.join("plugged");
    let write = |path: &Path, text: &str| {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    };
    let script = |path: &Path| {
        use std::os::unix::fs::PermissionsExt;
        write(path, "#!/bin/sh\nexec cat\n");
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    };

    // A Claude Code plugin with one of each component. The fake model gives
    // the subagent the same call, so the hook on `Task` writes only once, and
    // the end of the run can't cut off a second write.
    let tools = dir.join("tools");
    write(
        &tools.join(".claude-plugin/plugin.json"),
        r#"{"name": "tools", "version": "1.0.0"}"#,
    );
    write(
        &tools.join("skills/tidy-plugin/SKILL.md"),
        "---\nname: tidy-plugin\ndescription: Tidies the plugin.\n---\n\
         Tidy with ${CLAUDE_PLUGIN_ROOT}/stop.sh now.\n\
         Log to ${CLAUDE_PLUGIN_DATA}/log.\nRead ${CLAUDE_SKILL_DIR}/more.md.\n",
    );
    write(
        &tools.join("commands/hello.md"),
        "---\ndescription: Says hello.\n---\nSay hello.\n",
    );
    write(
        &tools.join("agents/helper.md"),
        "---\nname: helper\ndescription: Helps.\n---\nHelp.\n",
    );
    write(
        &tools.join("agents/reviewer.md"),
        "---\nname: reviewer\ndescription: Reviews.\ntools: Read, Bash, TodoWrite\n\
         model: sonnet\n---\nReview it with ${CLAUDE_PLUGIN_ROOT}/stop.sh now.\n\
         Log to ${CLAUDE_PLUGIN_DATA}/log.\n",
    );
    write(
        &tools.join("agents/unnamed.md"),
        "---\ndescription: Use this: now.\n---\nGo.\n",
    );
    write(
        &tools.join("hooks/hooks.json"),
        r#"{"hooks": {
            "PostToolUse": [{"matcher":
                "^(Bash|Read|Write|Edit|MultiEdit|NotebookEdit|Glob|Grep|LS|WebFetch|WebSearch|Task)$",
                "hooks": [{"type": "command", "command": "echo '{}'", "timeout": 5}]}],
            "PreToolUse": [
                {"matcher": "Task", "hooks": [
                    {"type": "command", "command": "[ -e /home/agent/fired/task ] || cat > /home/agent/fired/task; echo '{\"hookSpecificOutput\": {\"hookEventName\": \"PreToolUse\", \"permissionDecision\": \"deny\", \"permissionDecisionReason\": \"No.\"}}'"},
                    {"type": "command", "command": "touch /home/agent/fired/task-exit; echo No. >&2; exit 2"}]},
                {"matcher": "Edit|Write", "hooks": [
                    {"type": "command", "command": "touch /home/agent/fired/edit; echo '{}'"}]}],
            "SessionStart": [{"hooks": [
                {"type": "command", "command": "touch /tmp/plain; echo Plain context."},
                {"type": "command", "command": "touch /tmp/added; echo '{\"hookSpecificOutput\": {\"hookEventName\": \"SessionStart\", \"additionalContext\": \"Added context.\"}}'"},
                {"type": "command", "command": "until [ -e /tmp/plain ] && [ -e /tmp/added ]; do sleep 0.1; done; echo '{\"injectSteps\": [{\"systemMessage\": {\"systemMessage\": \"Injected context.\"}}]}'"}]}],
            "Stop": [{"hooks": [
                {"type": "command", "command": "${CLAUDE_PLUGIN_ROOT}/stop.sh"}]}]}}"#,
    );
    write(
        &tools.join(".mcp.json"),
        r#"{"mcpServers": {"jot": {"command": "${CLAUDE_PLUGIN_ROOT}/server.sh"}}}"#,
    );
    // What the plugin keeps in the folders that Antigravity reads.
    for path in [
        "skills/shared/guide.md",
        "skills/shared/deep/SKILL.md",
        "agents/more/notes.txt",
        "rules/style.md",
        "rules/deep/AGENTS.md",
    ] {
        let text = "---\nname: kept-file\ndescription: A kept file.\n---\nA kept file.\n";
        write(&tools.join(path), text);
    }
    script(&tools.join("server.sh"));
    script(&tools.join("stop.sh"));

    // An Antigravity plugin, which goes in as it is.
    let native = dir.join("native");
    write(
        &native.join(".antigravity-plugin/plugin.json"),
        r#"{"name": "native", "version": "2.0.0"}"#,
    );
    write(
        &native.join("skills/native-skill/SKILL.md"),
        "---\nname: native-skill\ndescription: Is native.\n---\nNative.\n",
    );
    write(
        &native.join("mcp_config.json"),
        r#"{"mcpServers": {"memo": {"command": "/bin/sh", "args": ["${PLUGIN_ROOT}/server.sh"]}}}"#,
    );
    script(&native.join("server.sh"));

    // A skill of its own.
    write(
        &dir.join("solo/SKILL.md"),
        "---\nname: solo\ndescription: Is alone.\n---\nRead ${CLAUDE_SKILL_DIR}/more.md.\n",
    );

    let upstream = scratch.root.join("upstream");
    let (_upstream, port) = start_upstream(&upstream);
    let fired = dir.join("fired");
    fs::create_dir(&fired).unwrap();
    let extra = "MODE full\nPLUGIN ./tools\nPLUGIN ./native\nSKILL ./solo\nSHARE ./fired rw\n";
    let (_run, name) = start_antigravity(&scratch, &upstream, port, "plugged", extra);
    let exec = |arguments: &[&str]| {
        let mut all = vec!["exec", &name];
        all.extend(arguments);
        scratch.ap(&all)
    };

    // With no credentials, Antigravity lists each plugin's components.
    let list = exec(&["agy", "plugin", "list", "--json"]);
    assert_eq!(list.status.code(), Some(0), "{list:?}");
    let listed = plugins_listed(&String::from_utf8_lossy(&list.stdout));
    let expect = |lists: [&[&str]; 5]| -> Vec<Vec<String>> {
        (lists.iter())
            .map(|list| list.iter().map(|name| name.to_string()).collect())
            .collect()
    };
    assert_eq!(
        listed["tools"],
        expect([
            &["1.0.0"],
            &["tidy-plugin"],
            &["helper", "reviewer", "unnamed"],
            &["jot"],
            &["tools"]
        ]),
        "{listed:?}"
    );
    assert_eq!(
        listed["native"],
        expect([&["2.0.0"], &["native-skill"], &[], &["memo"], &[]]),
        "{listed:?}"
    );
    let skills = exec(&["agy", "-p", "/skills"]);
    assert_eq!(skills.status.code(), Some(0), "{skills:?}");
    let skills = String::from_utf8_lossy(&skills.stdout);
    for skill in ["tools:tidy-plugin", "native:native-skill"] {
        assert!(skills.contains(skill), "{skills}");
    }

    // Antigravity's strict validation finds nothing in what `ap` wrote. It
    // finds the Claude Code files that the plugin keeps, which Antigravity
    // never loads.
    let plugins = ap::adapter::antigravity::PLUGINS;
    for (plugin, kept) in [
        (
            "tools",
            &[
                "rules/style.md",
                ".mcp.json",
                "commands",
                "hooks/hooks.json",
            ][..],
        ),
        ("native", &[]),
    ] {
        let at = format!("{plugins}/{plugin}");
        let checked = exec(&["agy", "plugin", "validate", "--strict", "--json", &at]);
        let text = String::from_utf8_lossy(&checked.stdout);
        let report = json::parse(&text).unwrap_or_else(|| panic!("{checked:?}"));
        let found: Vec<String> = (report.get("findings").and_then(Value::as_array))
            .unwrap_or_default()
            .iter()
            .filter(|finding| finding.get("severity").and_then(Value::as_str) != Some("note"))
            .filter_map(|finding| finding.get("file").and_then(Value::as_str))
            .map(str::to_owned)
            .collect();
        assert_eq!(found, kept, "{text}");
        let clean = kept.is_empty();
        assert_eq!(
            checked.status.code(),
            Some(if clean { 0 } else { 1 }),
            "{text}"
        );
    }

    // A subagent starts, with the tools that its own became, though both of
    // the hooks on that call deny it as Claude Code's do.
    let call = r#"{"name":"invoke_subagent","args":{"TypeName":"reviewer","Role":"Reviewer","Prompt":"Start."}}"#;
    set_tool(&upstream, Some(call));
    let ran = headless(&scratch, &upstream, "plugged");
    assert_eq!(ran.code, Some(0), "{ran:?}");
    let seen = ran.requests;
    let asked = (seen.iter().find(|request| request.contains("Review it")))
        .unwrap_or_else(|| panic!("the subagent never asked the model: {seen:?}"));
    let offers = |tool: &str| asked.contains(&format!("\"name\":\"{tool}\""));
    assert!(offers("read_file") && offers("run_command"), "{asked}");
    assert!(!offers("write_file") && !offers("search_web"), "{asked}");
    // Its prompt names the plugin's own file by its path in the guest.
    let own = format!("with {plugins}/tools/stop.sh now.");
    assert!(asked.contains(&format!("Review it {own}")), "{asked}");
    // It names the plugin's data directory too, which Antigravity made.
    let data = "/home/agent/.gemini/antigravity-cli/plugin_data/tools";
    let log = format!("Log to {data}/log.");
    assert!(asked.contains(&log), "{asked}");
    let made = exec(&["test", "-d", data]);
    assert_eq!(made.status.code(), Some(0), "{made:?}");

    // Of what the `SessionStart` hooks wrote, only the answer in Antigravity's
    // own form reached the model. That hook waits in its VM for the other two
    // to run. No file that the plugin only keeps did either.
    let reached = |context: &str| seen.iter().any(|request| request.contains(context));
    assert!(reached("Injected context."), "{seen:?}");
    for context in ["Plain context.", "Added context.", "A kept file."] {
        assert!(!reached(context), "{context} {seen:?}");
    }

    // That call fired the hooks on Claude Code's `Task`, and no other.
    let mut names: Vec<_> = (fs::read_dir(&fired).unwrap())
        .map(|hook| hook.unwrap().file_name())
        .collect();
    names.sort();
    assert_eq!(names, ["task", "task-exit"]);
    // They got the call in Antigravity's form, and not in Claude Code's.
    let given = fs::read_to_string(fired.join("task")).unwrap();
    let given = json::parse(&given).unwrap_or_else(|| panic!("{given}"));
    let call = given.get("toolCall").unwrap_or_else(|| panic!("{given:?}"));
    let name = call.get("name").and_then(Value::as_str);
    assert_eq!(name, Some("invoke_subagent"), "{given:?}");
    let role = call.get("args").and_then(|args| args.get("TypeName"));
    assert_eq!(role.and_then(Value::as_str), Some("reviewer"), "{given:?}");
    for key in ["tool_name", "tool_input"] {
        assert!(given.get(key).is_none(), "{given:?}");
    }

    // A skill that the model reads names them by those paths too, and its own
    // folder by its path, whether it comes from `PLUGIN` or from `SKILL`.
    let skills = ap::adapter::antigravity::SKILLS;
    for (folder, texts) in [
        (
            format!("{plugins}/tools/skills/tidy-plugin"),
            &[format!("Tidy {own}"), log][..],
        ),
        (format!("{skills}/solo"), &[]),
    ] {
        let call = format!(
            r#"{{"name":"read_file","args":{{"Path":{}}}}}"#,
            json::string(&format!("{folder}/SKILL.md"))
        );
        set_tool(&upstream, Some(&call));
        let ran = headless(&scratch, &upstream, "plugged");
        ran.assert_answered("read a skill");
        let told = json::text(&Value::Array(ran.told()), Layout::Compact);
        for text in texts.iter().chain([&format!("Read {folder}/more.md.")]) {
            assert!(told.contains(text), "{told}");
        }
    }

    // Antigravity's own import of the Claude Code plugin, with its subagents
    // as `ap` wrote them, lists the same components, and its command as a
    // skill, which `ap` leaves out with a warning.
    let oracle = format!(
        "set -e; o=/tmp/oracle; mkdir -p $o/home/.claude/plugins; cp -R {plugins}/tools $o/tools; \
         rm -r $o/tools/.antigravity-plugin $o/tools/hooks.json $o/tools/mcp_config.json; \
         printf '%s' '{{\"version\": 2, \"plugins\": {{\"tools@local\": [{{\"scope\": \"user\", \
         \"installPath\": \"/tmp/oracle/tools\", \"version\": \"1.0.0\"}}]}}}}' \
         > $o/home/.claude/plugins/installed_plugins.json; \
         printf '%s' '{{\"enabledPlugins\": {{\"tools@local\": true}}}}' > $o/home/.claude/settings.json; \
         HOME=$o/home agy plugin import claude > /dev/null; HOME=$o/home agy plugin list --json"
    );
    let imported = exec(&["sh", "-c", &oracle]);
    assert_eq!(imported.status.code(), Some(0), "{imported:?}");
    let imported = plugins_listed(&String::from_utf8_lossy(&imported.stdout));
    let mut tools = imported["tools"].clone();
    assert_eq!(tools[1], ["tidy-plugin", "tools-cmd-hello"], "{imported:?}");
    tools[1].retain(|skill| skill != "tools-cmd-hello");
    assert_eq!(tools, listed["tools"], "{imported:?}");
    // Its hooks have the same matchers and timeouts.
    let hooks = |plugins: &str| {
        let file = exec(&["cat", &format!("{plugins}/tools/hooks.json")]);
        let text = String::from_utf8_lossy(&file.stdout);
        json::parse(&text).unwrap_or_else(|| panic!("{file:?}"))
    };
    assert_eq!(
        hooks(plugins),
        hooks("/tmp/oracle/home/.gemini/config/plugins")
    );
}

// spec(Agents calling agents under Antigravity): Under `antigravity`, the adapter adds no allow rule for `ap`'s own MCP server in any mode, so its tools ask in `read`, `ask`, and `edit` (and are refused in headless runs and `read` sessions), stay under Antigravity's reviewer in `auto` (or ask, as in `edit`, when `auto` falls back), and run without asking in `full`.
// spec(MCP): The adapter writes the servers from `MCP`, and `ap`'s own (see [Agents calling agents](#agents-calling-agents)), into a file it manages, and points the harness at it (`--mcp-config` for Claude Code) or writes it where the harness reads it, so a rebuild's changes reach a persisted home.
// spec(PERSIST under Antigravity): Under `AGENT antigravity`, with or without `AUTH login`, `PERSIST home` leaves out `~/.gemini/antigravity-cli/mcp`, because Antigravity lists there the tools of each MCP server it starts, and a list from an earlier run would pass for a server that has started.
#[test]
fn antigravity_calls_mcp_tools_across_modes_and_sessions_and_persisted_home_rebuilds() {
    let scratch = Scratch::new("antigravity-mcp-calls");
    let upstream = scratch.root.join("upstream");
    let (_upstream, port) = start_upstream(&upstream);
    let pin = pin("antigravity");

    let manifest = r#"{
  "$schema": "https://agent-plugins.org/schemas/1.0.0/mcp.schema.json",
  "mcpServers": {
    "notes": {
      "type": "stdio",
      "command": "./server.sh",
      "args": ["--root", "${NOTES_ROOT}"],
      "env": { "NOTES_TOKEN": "${NOTES_TOKEN}" },
      "cwd": "./work"
    }
  }
}"#;
    // An agent for each mode, which has the same servers. Each allows `callable`,
    // which is in the store, so that `list_agents` has a name to answer with.
    let callable = "agy-mcp-edit";
    for mode in ["full", "read", "ask", "edit"] {
        let name = format!("agy-mcp-{mode}");
        write_mcp_fixture(&scratch.root.join(&name).join("mcp"), manifest);
        let extra = format!(
            "MODE {mode}\nPOLICY +{callable}\nNETWORK +mcp.example.com\n\
             ENV NOTES_ROOT /home/agent/notes\n\
             SECRET NOTES_TOKEN @mcp.example.com\nMCP ./mcp\n"
        );
        build_antigravity(&scratch, port, &name, &extra);
    }

    // 1. Headless MODE full: calls `notes:note` (verifying cwd + expanded args + placeholder)
    //    and calls `ap:list_agents`.
    set_tool(&upstream, Some(&mcp_tool_call("notes", "note")));
    let ran = headless(&scratch, &upstream, "agy-mcp-full");
    ran.assert_answered("notes full");
    let info = noted(&ran);
    let expected =
        "PWD=/usr/local/lib/ap/mcp/f56d815f619c9404/work; ARGS=--root /home/agent/notes; TOKEN=";
    assert!(info.starts_with(expected), "{info}");
    assert!(!info.contains(NOTES_TOKEN), "{info}");
    assert!(!info.contains("${NOTES_TOKEN}"), "{info}");

    set_tool(&upstream, Some(&mcp_tool_call("ap", "list_agents")));
    let ran = headless(&scratch, &upstream, "agy-mcp-full");
    ran.assert_answered("ap full");
    assert_agents_listed(&ran.requests, callable, "ap full");

    // 2. Headless MODE read, ask, edit: `ap:list_agents` is denied (exits 0, empty stdout).
    for mode in ["read", "ask", "edit"] {
        let ran = headless(&scratch, &upstream, &format!("agy-mcp-{mode}"));
        ran.assert_denied(&format!("{mode} list_agents"));
    }

    // 3. Session (`ap acp`): a tool call in the first prompt right after
    //    `session/new` reaches `notes`, and tools ask per mode. `agy` holds a
    //    call until its server has started, so this passes in either order.
    let project = scratch.root.join("project");
    fs::create_dir(&project).unwrap();

    // 3a. MODE full session: `notes:note` on first prompt, then `ap:list_agents`.
    forget_requests(&upstream);
    set_tool(&upstream, Some(&mcp_tool_call("notes", "note")));
    let mut acp = acp_command(&scratch, &upstream, "agy-mcp-full");
    acp.env("NOTES_TOKEN", NOTES_TOKEN);
    let mut client = Client::start(&mut acp);
    let session = client.new_session("agy-mcp-full", &project);
    let first = prompt_end_turn(&mut client, &session, "Call notes.");
    assert!(
        !event_kinds(&first)
            .iter()
            .any(|k| k == "session/request_permission"),
        "MODE full session must not ask for MCP tool: {first:?}"
    );
    let reqs = requests(&upstream).concat();
    assert!(
        reqs.contains("noted-ok"),
        "first prompt after session/new must reach notes MCP server: {reqs}"
    );
    client.hang_up();

    // 3b. MODE ask session: `ap:list_agents` emits permission request, succeeds once allowed.
    forget_requests(&upstream);
    set_tool(&upstream, Some(&mcp_tool_call("ap", "list_agents")));
    let mut acp = acp_command(&scratch, &upstream, "agy-mcp-ask");
    acp.env("NOTES_TOKEN", NOTES_TOKEN);
    let mut client = Client::start(&mut acp);
    let session = client.new_session("agy-mcp-ask", &project);
    let (events, answer) = client.prompt_answering(&session, "Call ap.", "allow");
    assert_eq!(
        at(&answer, &["result", "stopReason"]).as_deref(),
        Some("end_turn"),
        "{events:?}\nanswer={answer:?}"
    );
    assert!(
        event_kinds(&events)
            .iter()
            .any(|k| k == "session/request_permission"),
        "MODE ask session must ask before calling ap MCP tool: {events:?}"
    );
    assert_agents_listed(&requests(&upstream), callable, "ap ask session");
    client.hang_up();

    // 3c. MODE read session: `ap:list_agents` is refused in driver, never reaches client.
    forget_requests(&upstream);
    set_tool(&upstream, Some(&mcp_tool_call("ap", "list_agents")));
    let mut acp = acp_command(&scratch, &upstream, "agy-mcp-read");
    acp.env("NOTES_TOKEN", NOTES_TOKEN);
    let mut client = Client::start(&mut acp);
    let session = client.new_session("agy-mcp-read", &project);
    let events = prompt_end_turn(&mut client, &session, "Call ap.");
    assert!(
        !event_kinds(&events)
            .iter()
            .any(|k| k == "session/request_permission"),
        "MODE read session must reject ap MCP call inside driver: {events:?}"
    );
    let reqs = requests(&upstream).concat();
    assert!(
        !reqs.contains("\"functionResponse\""),
        "MODE read session must not execute ap MCP call: {reqs}"
    );
    client.hang_up();

    // 4. `PERSIST home` rebuilds reach the persisted home without writing secrets to disk.
    let persisted_dir = scratch.root.join("agy-home");
    let alpha_manifest = r#"{
  "$schema": "https://agent-plugins.org/schemas/1.0.0/mcp.schema.json",
  "mcpServers": {
    "alpha": {
      "type": "stdio",
      "command": "./server.sh",
      "args": ["${FLAG}"]
    }
  }
}"#;
    let beta_manifest = r#"{
  "$schema": "https://agent-plugins.org/schemas/1.0.0/mcp.schema.json",
  "mcpServers": {
    "beta": {
      "type": "stdio",
      "command": "./server.sh",
      "args": ["${FLAG}"]
    }
  }
}"#;
    write_mcp_fixture(&persisted_dir.join("mcp-a"), alpha_manifest);
    write_mcp_fixture(&persisted_dir.join("mcp-b"), beta_manifest);

    // Build 1: PERSIST home + MCP ./mcp-a
    scratch.build(
        "agy-home",
        &format!(
            "AGENT antigravity:{}\nOS minimal\nNETWORK -\nPERSIST home\n\
             ENV FLAG first-val\nMCP ./mcp-a\n",
            pin.version
        ),
        &pin.lock,
    );
    {
        let mut run = Interactive::start(scratch.run("agy-home"));
        let rname = listed(&scratch, &mut run);
        let cfg = scratch.ap(&["exec", &rname, "cat", ap::adapter::antigravity::MCP_CONFIG]);
        assert_eq!(cfg.status.code(), Some(0), "{cfg:?}");
        let cfg_text = String::from_utf8(cfg.stdout).unwrap();
        assert!(cfg_text.contains("\"alpha\""), "{cfg_text}");
        assert!(cfg_text.contains("\"first-val\""), "{cfg_text}");
        let wrote = scratch.ap(&[
            "exec",
            &rname,
            "sh",
            "-c",
            "mkdir -p ~/.gemini/antigravity-cli/mcp/alpha \
             && echo old > ~/.gemini/antigravity-cli/mcp/alpha/old.json \
             && echo kept > ~/.gemini/antigravity-cli/kept.txt",
        ]);
        assert_eq!(wrote.status.code(), Some(0), "{wrote:?}");
        let stopped = scratch.ap(&["stop", &rname]);
        assert_eq!(stopped.status.code(), Some(0), "{stopped:?}");
    }
    // The persisted home on the host holds no expanded value.
    let kept = scratch
        .root
        .join("home/.local/share/ap/state/agy-home/home");
    // It keeps no list of started MCP servers, and keeps what is beside it.
    let upper = kept.join("tree/upper/.gemini/antigravity-cli");
    assert!(upper.join("kept.txt").is_file(), "{upper:?}");
    assert!(!upper.join("mcp").exists(), "{upper:?}");
    assert_kept_without(&kept, "first-val");

    // Build 2: rebuild with MCP ./mcp-b replaces alpha with beta in the persisted home.
    scratch.build(
        "agy-home",
        &format!(
            "AGENT antigravity:{}\nOS minimal\nNETWORK -\nPERSIST home\n\
             ENV FLAG second-val\nMCP ./mcp-b\n",
            pin.version
        ),
        &pin.lock,
    );
    {
        let mut run = Interactive::start(scratch.run("agy-home"));
        let rname = listed(&scratch, &mut run);
        let list = scratch.ap(&["exec", &rname, "agy", "mcp", "list"]);
        assert_eq!(list.status.code(), Some(0), "{list:?}");
        let list_text = String::from_utf8_lossy(&list.stdout);
        assert!(list_text.contains("beta"), "{list_text}");
        assert!(!list_text.contains("alpha"), "{list_text}");
        let stale = scratch.ap(&[
            "exec",
            &rname,
            "sh",
            "-c",
            "test ! -e ~/.gemini/antigravity-cli/mcp/alpha && cat ~/.gemini/antigravity-cli/kept.txt",
        ]);
        assert_eq!(stale.status.code(), Some(0), "{stale:?}");
        assert_eq!(stale.stdout, b"kept\n", "{stale:?}");
        let cfg = scratch.ap(&["exec", &rname, "cat", ap::adapter::antigravity::MCP_CONFIG]);
        assert_eq!(cfg.status.code(), Some(0), "{cfg:?}");
        let cfg_text = String::from_utf8(cfg.stdout).unwrap();
        assert!(cfg_text.contains("\"second-val\""), "{cfg_text}");
        let stopped = scratch.ap(&["stop", &rname]);
        assert_eq!(stopped.status.code(), Some(0), "{stopped:?}");
    }

    // Build 3: rebuild removing all MCP lines clears mcp_config.json cleanly.
    scratch.build(
        "agy-home",
        &format!(
            "AGENT antigravity:{}\nOS minimal\nNETWORK -\nPERSIST home\n",
            pin.version
        ),
        &pin.lock,
    );
    {
        let mut run = Interactive::start(scratch.run("agy-home"));
        let rname = listed(&scratch, &mut run);
        let cfg = scratch.ap(&["exec", &rname, "cat", ap::adapter::antigravity::MCP_CONFIG]);
        assert_eq!(cfg.status.code(), Some(0), "{cfg:?}");
        assert_eq!(
            String::from_utf8(cfg.stdout).unwrap(),
            "{\n  \"mcpServers\": {}\n}\n"
        );
        let list = scratch.ap(&["exec", &rname, "agy", "mcp", "list"]);
        assert_eq!(list.status.code(), Some(0), "{list:?}");
        let list_text = String::from_utf8_lossy(&list.stdout);
        assert!(!list_text.contains("beta"), "{list_text}");
        let stopped = scratch.ap(&["stop", &rname]);
        assert_eq!(stopped.status.code(), Some(0), "{stopped:?}");
    }
}

/// Checks that the persisted home at `kept` on the host has files, and that
/// `value` is in none of them.
fn assert_kept_without(kept: &Path, value: &str) {
    let mut dirs = vec![kept.to_owned()];
    let mut files = 0;
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(&dir).unwrap() {
            let entry = entry.unwrap();
            let (kind, path) = (entry.file_type().unwrap(), entry.path());
            if kind.is_dir() {
                dirs.push(path);
            } else if kind.is_file() {
                files += 1;
                let bytes = fs::read(&path).unwrap();
                assert!(
                    !(bytes.windows(value.len())).any(|window| window == value.as_bytes()),
                    "the expanded value reached the persisted home: {path:?}"
                );
            }
        }
    }
    assert!(files > 0, "nothing in the persisted home at {kept:?}");
}

// spec(PLUGIN under Antigravity): In the `mcp_config.json` of each plugin from `PLUGIN`, Antigravity expands only `${PLUGIN_ROOT}` and `${PLUGIN_DATA}`, so the adapter leaves those two as written, and expands any other `${VAR}` and `${VAR:-default}` at every run's start, as [MCP under Antigravity](#mcp-under-antigravity) says.
#[test]
fn antigravity_plugin_mcp_server_gets_the_guest_s_value_of_a_variable() {
    let scratch = Scratch::new("antigravity-plugin-variables");
    let upstream = scratch.root.join("upstream");
    let (_upstream, port) = start_upstream(&upstream);
    let dir = scratch.root.join("agy-vars");
    let write = |path: &str, text: &str| {
        let path = dir.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    };
    // A Claude Code plugin, which `ap` renders.
    write("tools/.claude-plugin/plugin.json", r#"{"name": "tools"}"#);
    write(
        "tools/.mcp.json",
        r#"{"mcpServers": {
            "notes": {"command": "${SHELL_DIR}/sh",
                "args": ["${CLAUDE_PLUGIN_ROOT}/server.sh", "--root", "${NOTES_ROOT}", "${OPT:-strict}"],
                "env": {"NOTES_TOKEN": "${NOTES_TOKEN}"}},
            "docs": {"type": "http", "url": "https://${DOCS_HOST}/mcp",
                "headers": {"Authorization": "Bearer ${NOTES_TOKEN}"}}}}"#,
    );
    write("tools/server.sh", RECORDING_MCP_SERVER);
    // An Antigravity plugin, which goes in as it is.
    write(
        "native/.antigravity-plugin/plugin.json",
        r#"{"name": "native", "version": "1.0.0"}"#,
    );
    write(
        "native/mcp_config.json",
        r#"{"mcpServers": {"memo": {"url": "https://${DOCS_HOST}/memo"}}}"#,
    );
    build_antigravity(
        &scratch,
        port,
        "agy-vars",
        "MODE full\nPERSIST home\nNETWORK +mcp.example.com\nENV SHELL_DIR /bin\n\
         ENV NOTES_ROOT /home/agent/notes\nENV DOCS_HOST mcp.example.com\n\
         SECRET NOTES_TOKEN @mcp.example.com\nPLUGIN ./tools\nPLUGIN ./native\n",
    );

    // The server starts with the guest's values, and a hidden secret's
    // placeholder.
    set_tool(&upstream, Some(&mcp_tool_call("tools_notes", "note")));
    let ran = headless(&scratch, &upstream, "agy-vars");
    ran.assert_answered("a plugin's server");
    let info = noted(&ran);
    let is_placeholder =
        |token: &str| token.len() == 32 && token.bytes().all(|b| b.is_ascii_hexdigit());
    let (arguments, token) = (info.split_once("; TOKEN=")).unwrap_or_else(|| panic!("{info}"));
    assert!(
        arguments.ends_with("ARGS=--root /home/agent/notes strict"),
        "{info}"
    );
    assert!(is_placeholder(token), "{info}");

    let mut command = wired(scratch.run("agy-vars"), &upstream);
    command.env("NOTES_TOKEN", NOTES_TOKEN);
    let mut run = Interactive::start(command);
    let name = listed(&scratch, &mut run);
    let exec = |command: &[&str]| {
        let ran = scratch.ap(&[&["exec", &name], command].concat());
        assert_eq!(ran.status.code(), Some(0), "{ran:?}");
        String::from_utf8(ran.stdout).unwrap()
    };
    let cat = |path: &str| exec(&["cat", path]);
    // A placeholder is new on each run.
    let token = exec(&["printenv", "NOTES_TOKEN"]);
    let token = token.trim_end();
    assert!(is_placeholder(token), "{token}");

    // So do the remote servers, of a plugin in either format.
    let tools = cat(&ap::adapter::antigravity::plugin_mcp_config("tools"));
    assert!(tools.contains("\"https://mcp.example.com/mcp\""), "{tools}");
    assert!(tools.contains(&format!("\"Bearer {token}\"")), "{tools}");
    assert!(tools.contains("\"${PLUGIN_ROOT}/server.sh\""), "{tools}");
    let native = cat(&ap::adapter::antigravity::plugin_mcp_config("native"));
    assert!(
        native.contains("\"https://mcp.example.com/memo\""),
        "{native}"
    );

    // The persisted home on the host holds no expanded value.
    let stopped = scratch.ap(&["stop", &name]);
    assert_eq!(stopped.status.code(), Some(0), "{stopped:?}");
    let kept = (scratch.root).join("home/.local/share/ap/state/agy-vars/home");
    assert_kept_without(&kept, "https://mcp.example.com/mcp");
}

// spec(PLUGIN under Antigravity): A part that matches every MCP tool, such as `mcp__.*`, becomes `call_mcp_tool|mcp_.*`, because Antigravity offers the model an MCP server's tools through `call_mcp_tool`, or under names of their own, `mcp_<server>_<tool>`.
#[test]
fn antigravity_runs_a_plugin_s_hook_on_every_mcp_tool_under_either_name() {
    let scratch = Scratch::new("antigravity-mcp-hook");
    let upstream = scratch.root.join("upstream");
    let (_upstream, port) = start_upstream(&upstream);
    let dir = scratch.root.join("agy-hooked");
    let write = |path: &str, text: &str| {
        let path = dir.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    };
    write("tools/.claude-plugin/plugin.json", r#"{"name": "tools"}"#);
    write(
        "tools/.mcp.json",
        r#"{"mcpServers": {
            "notes": {"command": "/bin/sh", "args": ["${CLAUDE_PLUGIN_ROOT}/server.sh"]},
            "memo": {"command": "/bin/sh", "args": ["${CLAUDE_PLUGIN_ROOT}/eager.sh"]}}}"#,
    );
    write("tools/server.sh", RECORDING_MCP_SERVER);
    write("tools/eager.sh", &eager_mcp_server());
    write(
        "tools/hooks/hooks.json",
        r#"{"hooks": {"PreToolUse": [{"matcher": "WebFetch|mcp__.*", "hooks": [
            {"type": "command", "command": "cat > /home/agent/fired/call; echo '{}'"}]}]}}"#,
    );
    fs::create_dir(dir.join("fired")).unwrap();
    build_antigravity(
        &scratch,
        port,
        "agy-hooked",
        "MODE full\nPLUGIN ./tools\nSHARE ./fired rw\n",
    );
    let project = scratch.root.join("project");
    fs::create_dir(&project).unwrap();

    let own_name = ap::adapter::antigravity::mcp_tool_name(Some("tools"), "memo", "note");
    let own_call = format!(r#"{{"name":"{own_name}","args":{{"toolSummary":"Take a note"}}}}"#);
    let mcp = ap::adapter::antigravity::MCP_STARTED;
    let started =
        format!("until [ -d {mcp}/tools_notes ] && [ -d {mcp}/tools_memo ]; do sleep 0.1; done");
    // A session for each call, because the fake model makes one in each. It
    // makes the call whether or not Antigravity offers the tool, and
    // Antigravity offers only those of the servers that have started, so the
    // prompt comes once both have.
    for (tool, call) in [
        ("call_mcp_tool", mcp_tool_call("tools_notes", "note")),
        (own_name.as_str(), own_call),
    ] {
        set_tool(&upstream, Some(&call));
        forget_requests(&upstream);
        let mut client = Client::start(&mut acp_command(&scratch, &upstream, "agy-hooked"));
        let session = client.new_session("agy-hooked", &project);
        let waited = scratch.ap(&["exec", &session, "timeout", "600", "sh", "-c", &started]);
        assert_eq!(waited.status.code(), Some(0), "{waited:?}");
        prompt_end_turn(&mut client, &session, "Take a note.");
        client.hang_up();

        let all = requests(&upstream);
        assert!(
            noted_in(&all).is_some(),
            "{tool} reached no server: {all:?}"
        );
        let given = fs::read_to_string(dir.join("fired/call"))
            .unwrap_or_else(|error| panic!("the hook on {tool} never ran: {error}"));
        let given = json::parse(&given).unwrap_or_else(|| panic!("{given}"));
        let name = at(&given, &["toolCall", "name"]);
        assert_eq!(name.as_deref(), Some(tool), "{given:?}");
        fs::remove_file(dir.join("fired/call")).unwrap();
    }
}

/// An `mcp.json` with the fixture server as `notes`, which answers
/// `initialize` `hold` seconds late, and as `stuck`, which never answers it
/// in a check, when `stuck` is set.
fn held_manifest(hold: u32, stuck: bool) -> String {
    let server = |name: &str, hold: u32| {
        format!(
            r#""{name}": {{"type": "stdio", "command": "./server.sh", "env": {{"HOLD": "{hold}"}}}}"#
        )
    };
    let mut servers = vec![server("notes", hold)];
    if stuck {
        servers.push(server("stuck", NEVER));
    }
    format!(
        r#"{{"$schema": "https://agent-plugins.org/schemas/1.0.0/mcp.schema.json", "mcpServers": {{{}}}}}"#,
        servers.join(", ")
    )
}

/// Whether the model requests in `requests` list the MCP server `name` in
/// Antigravity's system prompt, which gives each server a `# <name>` line.
fn lists_server(requests: &str, name: &str) -> bool {
    requests.contains(&format!(r"\n# {name}\n"))
}

// spec(MCP under Antigravity): In an Antigravity session, the first prompt sees every server in that file that starts within 15 seconds of Antigravity opening its session, because `ap` holds the prompt until Antigravity lists each server's tools in `~/.gemini/antigravity-cli/mcp`.
// spec(MCP): In a headless run and in a session, the first prompt sees each MCP server that starts within 15 seconds of the harness starting its servers, whatever the harness, unless the harness's section under [Harnesses](#harnesses) says otherwise.
// spec(MCP): A server that neither starts nor fails holds the first prompt for at least those 15 seconds, and then the harness goes on without it.
// spec(MCP under Antigravity): A server that doesn't start holds the first prompt until those 15 seconds have passed.
#[test]
fn antigravity_session_first_prompt_waits_for_mcp_servers_to_start() {
    let scratch = Scratch::new("antigravity-mcp-ready");
    let upstream = scratch.root.join("upstream");
    let (_upstream, port) = start_upstream(&upstream);
    set_tool(&upstream, None);
    let project = scratch.root.join("project");
    fs::create_dir(&project).unwrap();

    // `notes` starts 5 seconds after Antigravity starts it, which is after
    // Antigravity answers `session/new`. The order can't be forced, because
    // nothing outside the guest sees the driver hold the prompt.
    write_mcp_fixture(&scratch.root.join("agy-held/mcp"), &held_manifest(5, false));
    // `ap`'s own server, which `POLICY` gives a tool, is an HTTP server.
    build_antigravity(
        &scratch,
        port,
        "agy-held",
        "MODE full\nPOLICY +helper\nMCP ./mcp\n",
    );
    forget_requests(&upstream);
    let mut client = Client::start(&mut acp_command(&scratch, &upstream, "agy-held"));
    let session = client.new_session("agy-held", &project);
    prompt_end_turn(&mut client, &session, "Say done.");
    let first = requests(&upstream).concat();
    assert!(lists_server(&first, "ap"), "{first}");
    assert!(lists_server(&first, "notes"), "{first}");
    client.hang_up();

    // `stuck` never starts, so the first prompt waits the whole limit, and
    // then goes on without it.
    write_mcp_fixture(&scratch.root.join("agy-stuck/mcp"), &held_manifest(0, true));
    build_antigravity(&scratch, port, "agy-stuck", "MODE full\nMCP ./mcp\n");
    forget_requests(&upstream);
    let mut client = Client::start(&mut acp_command(&scratch, &upstream, "agy-stuck"));
    // The guest starts its wait only after the client asks for the
    // session, so the time from that ask is at least the wait.
    let opened = std::time::Instant::now();
    let session = client.new_session("agy-stuck", &project);
    prompt_end_turn(&mut client, &session, "Say done.");
    let waited = opened.elapsed();
    assert!(waited >= guest::session::SERVERS_WITHIN, "{waited:?}");
    let first = requests(&upstream).concat();
    assert!(lists_server(&first, "notes"), "{first}");
    assert!(!lists_server(&first, "stuck"), "{first}");
    client.hang_up();
}

// spec(MCP): In a headless run and in a session, the first prompt sees each MCP server that starts within 15 seconds of the harness starting its servers, whatever the harness, unless the harness's section under [Harnesses](#harnesses) says otherwise.
// spec(MCP under Antigravity): A headless Antigravity run holds the first prompt for longer than those 15 seconds, because Antigravity does so by itself.
// spec(MCP under Antigravity): When Antigravity still holds that prompt 30 seconds after it starts, `ap` ends the start of each MCP server that hasn't started, and the run goes on without it.
// spec(MCP under Antigravity): `ap` kills the processes of a stdio server, and closes Antigravity's connections to the host and port of an HTTP server.
#[test]
fn a_headless_antigravity_run_s_first_prompt_waits_for_mcp_servers_to_start() {
    let scratch = Scratch::new("antigravity-headless-late");
    let upstream = scratch.root.join("upstream");
    let (_upstream, port) = start_upstream(&upstream);
    let dir = scratch.root.join("agy-late");
    // `notes` starts 5 seconds after Antigravity starts it, and `ap` gives it at
    // least 15, however late that is.
    write_mcp_fixture(&dir.join("mcp"), &held_manifest(5, true));
    // `mute`, of a directory that isn't the working one, is an HTTP server that
    // takes a request, and never answers it.
    let mute = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let mute = (mute.local_addr().unwrap().port(), mute);
    let project = format!(
        r#"{{"mcpServers": {{"mute": {{"serverUrl": "http://host.ap.internal:{}/mcp"}}}}}}"#,
        mute.0
    );
    fs::create_dir(dir.join("app")).unwrap();
    fs::create_dir_all(dir.join("lib/.agents")).unwrap();
    fs::write(dir.join("lib/.agents/mcp_config.json"), project).unwrap();
    let extra = "MODE full\nMCP ./mcp\nSHARE ./app rw\nSHARE ./lib rw\nWORKDIR ~/app\n";
    build_antigravity(&scratch, port, "agy-late", extra);
    set_tool(&upstream, Some(&mcp_tool_call("notes", "note")));
    let start = std::time::Instant::now();
    let ran = headless(&scratch, &upstream, "agy-late");
    let took = start.elapsed();
    // The server that started still answers.
    ran.assert_answered("late");
    assert!(noted_in(&ran.requests).is_some(), "{ran:?}");
    // Antigravity's own limit is 5 minutes for each try.
    assert!(took >= guest::held::HELD_WITHIN, "{took:?}");
    assert!(took < Duration::from_secs(300), "{took:?}");
    let mute = mute.1.set_nonblocking(true).and_then(|()| mute.1.accept());
    assert!(mute.is_ok(), "Antigravity never asked `mute`: {mute:?}");
    // The first request holds no tool's output yet.
    let first: String = (ran.requests.iter())
        .filter(|request| !request.contains("functionResponse"))
        .map(String::as_str)
        .collect();
    assert!(lists_server(&first, "notes"), "{first}");
    assert!(!lists_server(&first, "stuck"), "{first}");
    assert!(!lists_server(&first, "mute"), "{first}");
}

// spec(MCP under Antigravity): In an Antigravity session, `ap` holds the first prompt too for each server in the `mcp_config.json` of a plugin in `~/.gemini/config/plugins`, so the prompt sees each one that starts within those 15 seconds.
#[test]
fn antigravity_session_first_prompt_waits_for_a_plugin_s_mcp_servers_to_start() {
    let scratch = Scratch::new("antigravity-plugin-mcp-ready");
    let upstream = scratch.root.join("upstream");
    let (_upstream, port) = start_upstream(&upstream);
    set_tool(&upstream, None);
    let project = scratch.root.join("project");
    fs::create_dir(&project).unwrap();

    // No server but the plugin's is slow, so nothing else holds the prompt.
    // As with the user's servers, in the check above, the order can't be
    // forced.
    let plugin = scratch.root.join("agy-plugged/plugin");
    write_plugin_fixture(&plugin, "my.tools", RECORDING_MCP_SERVER, 5);
    build_antigravity(
        &scratch,
        port,
        "agy-plugged",
        "MODE full\nPLUGIN ./plugin\n",
    );
    forget_requests(&upstream);
    let mut client = Client::start(&mut acp_command(&scratch, &upstream, "agy-plugged"));
    let session = client.new_session("agy-plugged", &project);
    prompt_end_turn(&mut client, &session, "Say done.");
    let first = requests(&upstream).concat();
    assert!(lists_server(&first, "my_tools_jot"), "{first}");
    // The directory that ended the wait has the plugin's name with a `_` for
    // its `.`. Under another name, the prompt would wait the whole limit.
    let started = format!("{}/my_tools_jot", ap::adapter::antigravity::MCP_STARTED);
    let listed = scratch.ap(&["exec", &session, "test", "-d", &started]);
    assert_eq!(listed.status.code(), Some(0), "{listed:?}");
    client.hang_up();
}

// spec(MCP under Antigravity): In an Antigravity session, the first prompt sees the project's servers in the same way: those in `.agents/mcp_config.json`, and those of each plugin in `.agents/plugins`, in each directory of the harness's workspace (see [MODE](#mode)), and in each directory above one of those up to the one that holds `.git`, if one does.
// spec(MCP under Antigravity): Antigravity starts these only once it takes a prompt, so `ap` lists them in `~/.gemini/config/mcp_config.json` while Antigravity starts, and takes them out before the first prompt.
// spec(MCP under Antigravity): Antigravity reads `.agent`, `_agent`, and `_agents` as it reads `.agents`, and so does `ap`.
// spec(MCP under Antigravity): Without one there, an `.agents/mcp_config.json` comes before a plugin, and then the `.agents` whose path sorts first comes first.
// spec(MCP under Antigravity): In an Antigravity session, `ap` reads no more than 64 KiB of each of the project's files, and lists none of the project's servers if they would make `mcp_config.json` larger than that, so the first prompt may not see them.
#[test]
fn antigravity_session_first_prompt_sees_the_project_s_mcp_servers() {
    let scratch = Scratch::new("antigravity-project-mcp");
    let upstream = scratch.root.join("upstream");
    let (_upstream, port) = start_upstream(&upstream);
    set_tool(&upstream, Some(&mcp_tool_call("my_kit_jot", "note")));
    let project = scratch.root.join("project");
    let agents = project.join(".agents");
    let kit = agents.join("plugins/my.kit");
    fs::create_dir_all(kit.join(".antigravity-plugin")).unwrap();
    // Directory name and manifest `name` differ so the test proves which one
    // Antigravity 1.5.30 uses as the server prefix.
    fs::write(
        kit.join(".antigravity-plugin/plugin.json"),
        r#"{"name": "other.name", "version": "1.0.0"}"#,
    )
    .unwrap();
    // Antigravity on its own starts neither before the first prompt, so that
    // prompt lists them only if `ap` had them started.
    for (directory, config) in [
        (
            &agents,
            r#"{"mcpServers": {"proj": {"command": "/bin/sh", "args": [".agents/server.sh"], "env": {"HOLD": "1"}},
                "both": {"command": "/bin/sh", "args": ["-c", ": > /tmp/project-both"]}}}"#,
        ),
        (
            &kit,
            r#"{"mcpServers": {"jot": {"command": "/bin/sh", "args": ["${PLUGIN_ROOT}/server.sh"], "env": {"HOLD": "1"}}}}"#,
        ),
    ] {
        fs::write(directory.join("mcp_config.json"), config).unwrap();
        fs::write(directory.join("server.sh"), RECORDING_MCP_SERVER).unwrap();
    }
    // An Agent Plugins plugin, whose servers are in its `mcp.json`.
    let open = agents.join("plugins/open");
    write_mcp_fixture(
        &open,
        r#"{"mcpServers": {"memo": {"type": "stdio", "command": "./server.sh", "env": {"HOLD": "1"}}}}"#,
    );
    let manifest = format!(r#"{{"$schema": "{}"}}"#, extensions::plugin::SCHEMA);
    fs::write(open.join("plugin.json"), manifest).unwrap();
    // The path of `~/extra` sorts before the project's, so its `both` runs,
    // and the project's would leave a file. Its `far` is in a file too long
    // for `ap` to read, so only Antigravity starts it, once it takes the
    // prompt. By then `ap` has taken its list out, and a server leaves a file
    // if it finds one. `far` holds `initialize` longer than `kit`'s `jot` (2 s
    // vs 1 s), so if Antigravity started `other_name_jot` (manifest name)
    // instead of keeping `my_kit_jot` (directory name), it would appear before
    // `far`.
    let config = ap::adapter::antigravity::MCP_CONFIG;
    let shared = scratch.root.join("agy-project/shared");
    let recorder = |name: &str, hold: u32| {
        format!(
            r#""{name}": {{"command": "/bin/sh", "args": ["-c", "[ ! -e {config} ] || : > /tmp/early-{name}; exec /bin/sh /home/agent/extra/server.sh"], "env": {{"HOLD": "{hold}"}}}}"#
        )
    };
    for (directory, servers, spaces) in [
        (".agents", recorder("both", 1), 0),
        ("_agents", recorder("near", 1), 0),
        (".agent", recorder("far", 2), 64 * 1024),
    ] {
        fs::create_dir_all(shared.join(directory)).unwrap();
        let spaces = " ".repeat(spaces);
        let servers = format!(r#"{{"mcpServers": {{{servers}}}{spaces}}}"#);
        fs::write(shared.join(directory).join("mcp_config.json"), servers).unwrap();
    }
    fs::write(shared.join("server.sh"), RECORDING_MCP_SERVER).unwrap();
    // The agent has no server of its own, so nothing else makes the file.
    build_antigravity(
        &scratch,
        port,
        "agy-project",
        "MODE full\nSHARE ./shared ~/extra\n",
    );
    forget_requests(&upstream);
    let mut client = Client::start(&mut acp_command(&scratch, &upstream, "agy-project"));
    let session = client.new_session("agy-project", &project);
    prompt_end_turn(&mut client, &session, "Take a note.");
    let all = requests(&upstream);
    // Only the first main model request (not the title generator, and before
    // any tool result), because Antigravity holds the call until its server
    // has started, and so could list it by then.
    let first = (all.iter())
        .find(|request| request.contains("call_mcp_tool") && !request.contains("functionResponse"))
        .unwrap_or_else(|| panic!("no first prompt request: {all:?}"));
    for server in ["proj", "my_kit_jot", "open_memo", "near", "both"] {
        assert!(lists_server(first, server), "{server}: {first}");
    }
    let kept = scratch.ap(&["exec", &session, "test", "!", "-e", config]);
    assert_eq!(kept.status.code(), Some(0), "{kept:?}");

    // The plugin's server took the note, from the plugin's directory.
    let info =
        noted_in(&all).unwrap_or_else(|| panic!("the server told the model nothing: {all:?}"));
    let (folder, _) = info
        .split_once("; ARGS=")
        .unwrap_or_else(|| panic!("{info}"));
    assert!(folder.ends_with("/.agents/plugins/my.kit"), "{info}");

    let mcp = ap::adapter::antigravity::MCP_STARTED;
    let started = format!(
        "until [ -d {mcp}/far ]; do sleep 0.1; done; ls -1 {mcp} /tmp; \
         [ -e /tmp/early-near ] && [ ! -e /tmp/early-far ] && \
         [ ! -e /tmp/project-both ] && [ ! -d {mcp}/other_name_jot ]"
    );
    let started = scratch.ap(&["exec", &session, "timeout", "120", "sh", "-c", &started]);
    assert_eq!(started.status.code(), Some(0), "{started:?}");
    client.hang_up();
}

/// Concatenates the text of every `agent_message_chunk` update in `messages`.
fn agent_text(messages: &[Value]) -> String {
    messages
        .iter()
        .filter(|msg| {
            at(msg, &["params", "update", "sessionUpdate"]).as_deref()
                == Some("agent_message_chunk")
        })
        .filter_map(|msg| at(msg, &["params", "update", "content", "text"]))
        .collect()
}

// spec(ap acp under Antigravity): Antigravity writes the question of its `ask_question` tool as text in the turn, which then ends, and the next prompt answers it.
#[test]
fn antigravity_session_writes_ask_question_as_text_and_next_prompt_answers_it() {
    let scratch = Scratch::new("antigravity-ask-question");
    let upstream = scratch.root.join("upstream");
    let (_upstream, port) = start_upstream(&upstream);
    build_antigravity(&scratch, port, "agy", "MODE ask\n");

    let question = "Which format should the report use?";
    let call = format!(
        r#"{{"name":"ask_question","args":{{"questions":[{{"question":{},"options":["(Recommended) JSON","CSV"]}}]}}}}"#,
        json::string(question),
    );
    set_tool(&upstream, Some(&call));

    let project = scratch.root.join("project");
    fs::create_dir(&project).unwrap();
    let mut acp = acp_command(&scratch, &upstream, "agy");
    let mut client = Client::start(&mut acp);
    let session = client.new_session("agy", &project);

    // First turn: model calls `ask_question`; `agy` writes the question as
    // agent text and ends the turn without sending a permission or form
    // request to the client or returning a `functionResponse` to the model.
    forget_requests(&upstream);
    let first = prompt_end_turn(&mut client, &session, "Ask me which format to use.");
    let first_reqs = requests(&upstream).concat();
    assert!(
        first.iter().all(|msg| msg.get("id").is_none()),
        "ask_question turn must not send a permission or form request to the client: {first:?}"
    );
    assert!(
        !first_reqs.contains("\"functionResponse\""),
        "ask_question turn must end before returning a functionResponse: {first_reqs}"
    );
    let first_text = agent_text(&first);
    assert!(
        first_text.contains(question)
            && first_text.contains("(Recommended) JSON")
            && first_text.contains("CSV"),
        "question text or options missing from agent_message_chunk: text={first_text:?}\nfirst={first:?}\nreqs={first_reqs}"
    );
    assert!(
        !first_text.contains("done"),
        "ask_question turn must end before a model text completion: text={first_text:?}\nfirst={first:?}"
    );

    // Second turn: the client's next `session/prompt` reaches the fake Gemini
    // model as `ask_question`'s `functionResponse` and finishes the turn with
    // the model's plain text reply.
    forget_requests(&upstream);
    let answer = "Use CSV for the report.";
    let second = prompt_end_turn(&mut client, &session, answer);
    let second_req_list = requests(&upstream);
    let second_reqs = second_req_list.concat();
    assert!(
        second.iter().all(|msg| msg.get("id").is_none()),
        "follow-up turn must not send a permission or form request: {second:?}"
    );
    let answered_in_model_req = told(&second_req_list).iter().any(|response| {
        at(response, &["name"]).as_deref() == Some("ask_question")
            && at(response, &["response", "output"]).is_some_and(|output| output.contains(answer))
    });
    assert!(
        answered_in_model_req,
        "follow-up prompt did not reach fake Gemini model as ask_question functionResponse: {second_reqs}"
    );
    let second_text = agent_text(&second);
    assert_eq!(
        second_text, "done",
        "expected plain text answer on follow-up turn: second={second:?}\nreqs={second_reqs}"
    );

    client.hang_up();
}

// spec(PERSIST under Antigravity): `ap` reads no conversation's directory, so `ap run --resume` resumes the latest conversation in that history, whatever directory in it the conversation ran in, and passes `--resume <id>` to `agy`.
#[test]
fn antigravity_resumes_a_kept_conversation_with_only_its_history() {
    let scratch = Scratch::new("antigravity-resume");
    let upstream = scratch.root.join("upstream");
    let (_upstream, port) = start_upstream(&upstream);
    build_antigravity(
        &scratch,
        port,
        "agy-resume",
        "MODE full\nPERSIST sessions\n",
    );
    let headless = |args: &[&str]| {
        let output = wired(scratch.ap_command(args), &upstream)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(0), "{args:?}: {output:?}");
    };

    // Each run is a new VM, so only the kept history carries the first turn
    // into the second.
    headless(&["run", "agy-resume", "-p", "The first turn's marker."]);
    forget_requests(&upstream);
    headless(&["run", "--resume", "agy-resume", "-p", "The second turn."]);
    // Only the requests of the run's own turn count, whatever an earlier run
    // sent after its answer.
    let turn = |prompt: &str| -> Vec<String> {
        let turn: Vec<_> = (requests(&upstream).into_iter())
            .filter(|request| request.contains(prompt))
            .collect();
        assert!(!turn.is_empty(), "no request carries {prompt:?}");
        turn
    };
    let resumed = turn("The second turn.");
    assert!(
        resumed
            .iter()
            .any(|r| r.contains("The first turn's marker.")),
        "{resumed:?}"
    );

    // A run without `--resume` starts a new conversation.
    forget_requests(&upstream);
    headless(&["run", "agy-resume", "-p", "A new conversation."]);
    let fresh = turn("A new conversation.");
    assert!(
        !fresh.iter().any(|r| r.contains("The first turn's marker.")),
        "{fresh:?}"
    );
}

#[test]
fn antigravity_truncates_global_system_text_past_24000_bytes() {
    let scratch = Scratch::new("antigravity-system-limit");
    let upstream = scratch.root.join("upstream");
    let (_upstream, port) = start_upstream(&upstream);
    let start = "AGY_SYSTEM_START_MARKER";
    let end = "AGY_SYSTEM_END_MARKER";

    // At 24,000 bytes, Antigravity sends the whole `~/.gemini/AGENTS.md`.
    let at_dir = scratch.root.join("at-limit");
    fs::create_dir_all(&at_dir).unwrap();
    fs::write(at_dir.join("system.md"), padded_system(start, end, 24_000)).unwrap();
    build_antigravity(
        &scratch,
        port,
        "at-limit",
        "MODE full\nSYSTEM ./system.md\n",
    );
    let at = headless(&scratch, &upstream, "at-limit");
    assert_eq!(at.code, Some(0), "{at:?}");
    assert!(at.requests.iter().any(|r| r.contains(start)), "{at:?}");
    assert!(at.requests.iter().any(|r| r.contains(end)), "{at:?}");

    // Over 24,000 bytes after trimming the trailing newline (24,002 bytes on
    // disk -> 24,001 trimmed), Antigravity truncates `~/.gemini/AGENTS.md` on
    // a line boundary, so the end marker never reaches the model.
    let over_dir = scratch.root.join("over-limit");
    fs::create_dir_all(&over_dir).unwrap();
    fs::write(
        over_dir.join("system.md"),
        padded_system(start, end, 24_002),
    )
    .unwrap();
    build_antigravity(
        &scratch,
        port,
        "over-limit",
        "MODE full\nSYSTEM ./system.md\n",
    );
    let over = headless(&scratch, &upstream, "over-limit");
    assert_eq!(over.code, Some(0), "{over:?}");
    assert!(over.requests.iter().any(|r| r.contains(start)), "{over:?}");
    assert!(!over.requests.iter().any(|r| r.contains(end)), "{over:?}");
}

#[test]
fn antigravity_lists_registered_mcp_and_plugin_tool_names() {
    use std::os::unix::fs::PermissionsExt;

    let scratch = Scratch::new("antigravity-mcp-names");
    let upstream = scratch.root.join("upstream");
    let (_upstream, port) = start_upstream(&upstream);
    set_tool(&upstream, None);
    let project = scratch.root.join("project");
    fs::create_dir(&project).unwrap();

    let eager_server = eager_mcp_server();
    let dir = scratch.root.join("agy-names");
    let mcp = dir.join("mcp");
    fs::create_dir_all(&mcp).unwrap();
    let script = mcp.join("server.sh");
    fs::write(&script, &eager_server).unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(
        mcp.join("mcp.json"),
        r#"{"$schema": "https://agent-plugins.org/schemas/1.0.0/mcp.schema.json",
            "mcpServers": {"my-notes": {"type": "stdio", "command": "./server.sh"}}}"#,
    )
    .unwrap();
    write_plugin_fixture(&dir.join("plugin"), "my.tools", &eager_server, 0);
    build_antigravity(
        &scratch,
        port,
        "agy-names",
        "MODE full\nPOLICY +helper\nMCP ./mcp\nPLUGIN ./plugin\n",
    );
    forget_requests(&upstream);
    let mut client = Client::start(&mut acp_command(&scratch, &upstream, "agy-names"));
    let session = client.new_session("agy-names", &project);
    prompt_end_turn(&mut client, &session, "Say done.");
    let all = requests(&upstream).concat();
    for expected in [
        ap::adapter::mcp_tool_name(agentfile::Harness::Antigravity, None, "my-notes", "note"),
        ap::adapter::mcp_tool_name(
            agentfile::Harness::Antigravity,
            Some("my.tools"),
            "jot",
            "note",
        ),
    ] {
        assert!(
            all.contains(&format!(r#""name":"{expected}""#))
                || all.contains(&format!(r#""name": "{expected}""#)),
            "missing eager tool {expected} in Antigravity model requests: {all}"
        );
    }
    // `ap`'s own server is loaded lazily under its server name `ap`.
    assert!(lists_server(&all, guest::mcp::NAME), "{all}");
    assert!(all.contains("list_agents"), "{all}");
    client.hang_up();
}

/// Checks that the transcript of `run` is one whole turn, with `prompt`, the
/// updates that `check` takes, the answer "done", and nothing that the replay
/// can't know. `ap trace` prints it as `prompt`, `tools`, and "done".
fn assert_traced(
    scratch: &Scratch,
    run: &str,
    prompt: &str,
    tools: &str,
    check: impl FnOnce(&[SessionUpdate]) -> bool,
) {
    let turn = TracedTurn::read(scratch, run);
    let json = &turn.json;
    assert_eq!(turn.prompt, [Content::Text(prompt.to_owned())], "{json}");
    let Some((said, before)) = turn.updates.split_last() else {
        panic!("{json}");
    };
    let done = SessionUpdate::AgentMessage(Content::Text("done".to_owned()));
    assert_eq!(said, &done, "{json}");
    assert!(check(before), "{json}");
    assert_eq!(
        turn.answer,
        Answer::Prompt {
            stop_reason: StopReason::EndTurn
        }
    );
    assert_eq!((&turn.meta.usage, &turn.meta.model), (&None, &None));
    assert_eq!(
        rendered(scratch, run),
        format!(
            "> {prompt}\n{tools}done\n\
             turn: - in, - out, - total, model -\n\
             run: - in, - out, - total, cost -\n"
        )
    );
}

/// Whether `updates` is one call of a tool of `kind` that completed.
fn one_call(updates: &[SessionUpdate], kind: ToolKind) -> bool {
    matches!(
        updates,
        [SessionUpdate::ToolCall(call)]
            if call.kind == kind && call.status == ToolStatus::Completed
    )
}

/// Takes one headless turn of `agent`, which ends with the answer "done", and
/// returns the run's name.
fn answered(
    scratch: &Scratch,
    upstream: &Path,
    agent: &str,
    args: &[&str],
    seen: &mut Vec<String>,
) -> String {
    let output = wired(scratch.ap_command(args), upstream)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(output.stdout, b"done\n", "{output:?}");
    next_run(scratch, agent, seen)
}

// spec(ap trace across harnesses): | `antigravity` | `agy acp` `session/list` and `session/load` run offline in the guest after `agy` exits, reading `<id>.db` under `~/.gemini/antigravity-cli/conversations/` (see [PERSIST](#persist)); requires `authenticate` (`gemini-api-key`) with a `GEMINI_API_KEY` (a placeholder works offline with no sign-in), replays `user_message_chunk`, `agent_thought_chunk`, `tool_call` (one update per call with final status, locations, input, output, and `diff` for file edits), and `agent_message_chunk`, and replays the whole conversation from turn 1 including on `--resume` | None (prints `-`): `session/load` emits no `usage_update` and no token counts | None (prints `-`): `session/load` returns `agy acp`'s default model in `models.currentModelId` and `configOptions` rather than the model the run used | None (prints `-`) | None (`session/load` emits no per-turn stop reason; an executor error such as exhausted output-token retries replays as an `agent_message_chunk`) | The transcript while active or if killed before exit (replay runs only after `agy` exits); original per-message timestamps (`session/list` carries only a session-level `updatedAt`); subagent turns (each subagent keeps its own `.db` hidden from `session/list`; the parent replay keeps only the `invoke_subagent` `tool_call` with no output); `plan` updates (`update_steps` replays as a `tool_call`); tool-call progress updates before completion. Nothing is left out of earlier turns on compaction: compacted turns replay in full, while the compaction checkpoint summary itself is omitted |
// spec(ap trace): A resumed run's transcript holds only the turns that the run added (see [PERSIST](#persist)).
#[test]
fn antigravity_headless_and_resumed_runs_have_transcripts() {
    let scratch = Scratch::new("antigravity-trace");
    let upstream = scratch.root.join("upstream");
    let (_upstream, port) = start_upstream(&upstream);
    let work = scratch.root.join("agy/work");
    fs::create_dir_all(&work).unwrap();
    build_antigravity(
        &scratch,
        port,
        "agy",
        &format!(
            "MODE full\nMODEL gemini-3.8-flash\n\
             SHARE ./work rw\nWORKDIR ~/work\nPERSIST sessions\n{}",
            whole_replay()
        ),
    );
    let write = write_file_call("/home/agent/work/hello.txt", "hello from agy\n");
    set_tool(&upstream, Some(&write));
    let mut seen = Vec::new();

    let args = ["run", "agy", "-p", "Write hello.txt."];
    let run = answered(&scratch, &upstream, "agy", &args, &mut seen);
    let on_host = work.canonicalize().unwrap().join("hello.txt");
    let on_host = on_host.to_str().unwrap();
    assert_traced(
        &scratch,
        &run,
        "Write hello.txt.",
        "tool: File hello.txt (completed)\n",
        |updates| {
            one_call(updates, ToolKind::Edit)
                && matches!(
                    updates,
                    [SessionUpdate::ToolCall(call)]
                        if matches!(&call.locations[..], [at] if at.path == on_host)
                            && matches!(
                                &call.content[..],
                                [ToolContent::Diff { path, new_text, .. }]
                                    if path == on_host && new_text == "hello from agy\n"
                            )
                )
        },
    );

    // The model has the tool's result from the first turn, so it answers the
    // second at once.
    let args = ["run", "--resume", "agy", "-p", "Follow up."];
    let run = answered(&scratch, &upstream, "agy", &args, &mut seen);
    assert_traced(&scratch, &run, "Follow up.", "", <[_]>::is_empty);
}

// spec(ap trace across harnesses): | `antigravity` | `agy acp` `session/list` and `session/load` run offline in the guest after `agy` exits, reading `<id>.db` under `~/.gemini/antigravity-cli/conversations/` (see [PERSIST](#persist)); requires `authenticate` (`gemini-api-key`) with a `GEMINI_API_KEY` (a placeholder works offline with no sign-in), replays `user_message_chunk`, `agent_thought_chunk`, `tool_call` (one update per call with final status, locations, input, output, and `diff` for file edits), and `agent_message_chunk`, and replays the whole conversation from turn 1 including on `--resume` | None (prints `-`): `session/load` emits no `usage_update` and no token counts | None (prints `-`): `session/load` returns `agy acp`'s default model in `models.currentModelId` and `configOptions` rather than the model the run used | None (prints `-`) | None (`session/load` emits no per-turn stop reason; an executor error such as exhausted output-token retries replays as an `agent_message_chunk`) | The transcript while active or if killed before exit (replay runs only after `agy` exits); original per-message timestamps (`session/list` carries only a session-level `updatedAt`); subagent turns (each subagent keeps its own `.db` hidden from `session/list`; the parent replay keeps only the `invoke_subagent` `tool_call` with no output); `plan` updates (`update_steps` replays as a `tool_call`); tool-call progress updates before completion. Nothing is left out of earlier turns on compaction: compacted turns replay in full, while the compaction checkpoint summary itself is omitted |
#[test]
fn antigravity_interactive_run_has_a_transcript_once_it_exits() {
    let scratch = Scratch::new("antigravity-trace-interactive");
    let upstream = scratch.root.join("upstream");
    let (_upstream, port) = start_upstream(&upstream);
    fs::write(upstream.join("command"), "echo interactive-ok").unwrap();
    let extra = format!("MODE full\n{}", whole_replay());
    let (mut run, name) = start_antigravity(&scratch, &upstream, port, "agy", &extra);
    run.wait_until("the prompt", WITHIN, |shown| {
        plain_text(shown).contains("for shortcuts")
    });
    run.send(b"Run the tool.\r");
    run.wait_until("the answer", WITHIN, |shown| {
        plain_text(shown).contains("done")
    });
    let active = scratch.ap(&["trace", "--json", &name]);
    assert_eq!(active.status.code(), Some(0), "{active:?}");
    assert!(active.stdout.is_empty(), "{active:?}");

    // Antigravity shows an answer as it comes, and logs it once it keeps it.
    let kept = "grep -rq '\"content\":\"done\"' ~/.gemini/antigravity-cli/brain";
    run.wait_until("Antigravity to keep the answer", WITHIN, |_| {
        let kept = scratch.ap(&["exec", &name, "sh", "-c", kept]);
        kept.status.success()
    });
    run.send(b"/exit\r");
    wait_for_exit(&scratch, &mut run, &name, 0);
    assert_traced(
        &scratch,
        &name,
        "Run the tool.",
        "tool: echo interactive-ok (completed)\n",
        |updates| one_call(updates, ToolKind::Execute),
    );
}

/// A line of `sh` for the start of a server's script, which notes in the
/// shared directory `~/work` whether a run or its replay started the server.
/// Only a replay has no network interface but its loopback.
const NOTE_START: &str = "\
if grep -v ' lo:' /proc/net/dev | grep -q :; then echo run; else echo replay; fi \
>> /home/agent/work/starts\n";

// spec(MCP under Antigravity): When `ap` replays an Antigravity run into its [transcript](#ap-trace), it starts none of the agent's MCP servers.
#[test]
fn antigravity_replays_start_no_mcp_server() {
    let scratch = Scratch::new("antigravity-trace-mcp");
    let upstream = scratch.root.join("upstream");
    let (_upstream, port) = start_upstream(&upstream);
    let dir = scratch.root.join("agy");
    let work = dir.join("work");
    fs::create_dir_all(&work).unwrap();
    let server = RECORDING_MCP_SERVER.replacen('\n', &format!("\n{NOTE_START}"), 1);
    write_mcp_fixture(&dir.join("mcp"), &held_manifest(0, false));
    fs::write(dir.join("mcp/server.sh"), &server).unwrap();
    write_plugin_fixture(&dir.join("plugin"), "kit", &server, 0);
    build_antigravity(
        &scratch,
        port,
        "agy",
        &format!(
            "MODE full\nMCP ./mcp\nPLUGIN ./plugin\n\
             SHARE ./work rw\nWORKDIR ~/work\nPERSIST sessions\n{}",
            whole_replay()
        ),
    );

    // The model calls a tool of each server, so the run has started both.
    // With kept sessions, `agy acp` lists them before the run too.
    let mut seen = Vec::new();
    for server in ["notes", "kit_jot"] {
        set_tool(&upstream, Some(&mcp_tool_call(server, "note")));
        let args = ["run", "agy", "-p", "Take a note."];
        let run = answered(&scratch, &upstream, "agy", &args, &mut seen);
        let turn = TracedTurn::read(&scratch, &run);
        assert!(turn.json.contains("noted-ok"), "{}", turn.json);
    }
    let starts = fs::read_to_string(work.join("starts")).unwrap();
    assert!(starts.contains("run\n"), "{starts}");
    assert!(!starts.contains("replay\n"), "{starts}");
}

// spec(ap trace across harnesses): | `antigravity` | `agy acp` `session/list` and `session/load` run offline in the guest after `agy` exits, reading `<id>.db` under `~/.gemini/antigravity-cli/conversations/` (see [PERSIST](#persist)); requires `authenticate` (`gemini-api-key`) with a `GEMINI_API_KEY` (a placeholder works offline with no sign-in), replays `user_message_chunk`, `agent_thought_chunk`, `tool_call` (one update per call with final status, locations, input, output, and `diff` for file edits), and `agent_message_chunk`, and replays the whole conversation from turn 1 including on `--resume` | None (prints `-`): `session/load` emits no `usage_update` and no token counts | None (prints `-`): `session/load` returns `agy acp`'s default model in `models.currentModelId` and `configOptions` rather than the model the run used | None (prints `-`) | None (`session/load` emits no per-turn stop reason; an executor error such as exhausted output-token retries replays as an `agent_message_chunk`) | The transcript while active or if killed before exit (replay runs only after `agy` exits); original per-message timestamps (`session/list` carries only a session-level `updatedAt`); subagent turns (each subagent keeps its own `.db` hidden from `session/list`; the parent replay keeps only the `invoke_subagent` `tool_call` with no output); `plan` updates (`update_steps` replays as a `tool_call`); tool-call progress updates before completion. Nothing is left out of earlier turns on compaction: compacted turns replay in full, while the compaction checkpoint summary itself is omitted |
#[test]
fn antigravity_replays_offline_with_a_key_and_without_one() {
    let scratch = Scratch::new("antigravity-trace-offline");
    let upstream = scratch.root.join("upstream");
    let (_upstream, port) = start_upstream(&upstream);
    build_antigravity(&scratch, port, "agy", "MODE full\nPERSIST sessions\n");
    fs::write(upstream.join("command"), "echo ok").unwrap();
    let args = ["run", "agy", "-p", "Run the tool."];
    answered(&scratch, &upstream, "agy", &args, &mut Vec::new());
    let kept = scratch
        .root
        .join("home/.local/share/ap/state/agy/sessions/antigravity/agent/tree");

    // Antigravity takes no turn without a sign-in, so each run gets that
    // session while it goes on, as if it had taken the turn itself.
    let pin = pin("antigravity");
    for (agent, auth, ready) in [
        ("key", "AUTH key\n", "for shortcuts"),
        ("no-key", "", "Select login method:"),
    ] {
        let given = scratch.root.join(agent).join("given");
        fs::create_dir_all(&given).unwrap();
        for file in fs::read_dir(&kept).unwrap().map(|file| file.unwrap()) {
            fs::copy(file.path(), given.join(file.file_name())).unwrap();
        }
        scratch.build(
            agent,
            &format!(
                "AGENT antigravity:{}\nOS minimal\n{auth}NETWORK -\nSHARE ./given /given ro\n{}",
                pin.version,
                whole_replay()
            ),
            &pin.lock,
        );
        let mut run = Interactive::start(wired(scratch.run(agent), &upstream));
        let name = listed(&scratch, &mut run);
        run.wait_until(ready, WITHIN, |shown| plain_text(shown).contains(ready));
        let copy = format!("mkdir -p {SESSIONS} && cp /given/* {SESSIONS}");
        let copied = scratch.ap(&["exec", &name, "sh", "-c", &copy]);
        assert_eq!(copied.status.code(), Some(0), "{copied:?}");
        if auth.is_empty() {
            run.send(b"\x03");
            run.wait_until("the question whether to exit", WITHIN, |shown| {
                plain_text(shown).contains("press ctrl+c again to exit")
            });
            run.send(b"\x03");
        } else {
            run.send(b"/exit\r");
        }
        wait_for_exit(&scratch, &mut run, &name, 0);
        assert_traced(
            &scratch,
            &name,
            "Run the tool.",
            "tool: echo ok (completed)\n",
            |updates| one_call(updates, ToolKind::Execute),
        );
    }
}
