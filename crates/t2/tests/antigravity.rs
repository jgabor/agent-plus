//! Real Antigravity (`agy`) in a guest, with no credentials: a static `ap`
//! builds an agent from Google's release, and `agy` runs headless turns
//! against the fake Gemini model in `fake-upstream`, and shows its settings
//! offline through `/config` with a dummy key.

#![cfg(target_os = "linux")]

use std::fmt;
use std::fs;
use std::io::{self, BufRead, BufReader};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use agentfile::{Auth, Effort, Mode};
use extensions::json::{self, Value};
use t1::client::{Client, at};

mod common;
use common::{
    Interactive, MCP_SERVER, Scratch, UPSTREAM_LINES, forget_requests, listed, pin, plain_text,
    requests, start_upstream,
};

/// A key in the shape of Google's Gemini API key, which isn't a real one.
const FAKE_KEY: &str = "AIzaSyNotARealKeyForT2Tests000000000000";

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

/// Options for one headless `agy` invocation in the guest.
struct Run<'a> {
    cwd: &'a str,
    model: Option<&'a str>,
    effort: Option<Effort>,
    mode: Mode,
    auth: Option<Auth>,
    workspace: &'a [&'a str],
}

/// How a headless `agy` invocation ended.
struct Ran {
    code: Option<i32>,
    stdout: String,
    stderr: String,
    peak_kib: u64,
    /// The requests that reached the fake Gemini model.
    requests: Vec<String>,
}

/// What Antigravity 1.5.30 prints when it loses the model's answer. It reads
/// its own copy of the conversation once, as soon as the turn ends, and on a
/// busy machine the answer may not be in that copy yet.
const LOST_ANSWER: &str = "warning: run ended with no output and no recorded error";

impl fmt::Debug for Ran {
    /// Leaves the requests out, because each holds Antigravity's whole prompt.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "code={:?} answered={} out={} err={}",
            self.code,
            self.answered(),
            self.stdout,
            self.stderr
        )
    }
}

impl Ran {
    /// Whether the result of a tool's call reached the model, which the fake
    /// one then answers.
    fn answered(&self) -> bool {
        self.requests
            .iter()
            .any(|request| request.contains("\"functionResponse\""))
    }

    /// Checks that the tool's call went through, and that `agy` printed the
    /// model's answer, or said that it lost it.
    fn assert_answered(&self, what: &str) {
        assert_eq!(self.code, Some(0), "{what}: {self:?}");
        assert!(self.answered(), "{what}: {self:?}");
        assert!(
            self.stdout.contains("done") || self.stderr.contains(LOST_ANSWER),
            "{what}: {self:?}"
        );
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

/// Writes `mode_settings` to `/tmp/probe-mode.json` inside the running VM
/// `run_name` and runs `agy` headless with the adapter's arguments, against
/// the fake Gemini model in `upstream`.
fn exec_agy(scratch: &Scratch, upstream: &Path, run_name: &str, run: Run<'_>) -> Ran {
    let version = pin("antigravity").version;
    let settings = ap::adapter::antigravity::mode_settings(
        version,
        run.mode,
        run.auth,
        run.cwd,
        run.workspace,
    );
    let settings_str = String::from_utf8(settings).unwrap();
    let mut agy_args =
        ap::adapter::antigravity::arguments(version, run.model, run.effort, run.mode, run.auth);
    let settings_path = "/tmp/probe-mode.json";
    for arg in &mut agy_args {
        if *arg == ap::adapter::antigravity::MODE_SETTINGS {
            *arg = settings_path.to_owned();
        }
    }
    agy_args.extend(ap::adapter::antigravity::workspace(run.workspace));
    agy_args.extend(["-p".to_owned(), "Run the tool.".to_owned()]);

    let script = r#"
printf '%s' "$1" > /tmp/probe-mode.json
cd "$2"
shift 2
/usr/local/bin/agy "$@" &
pid=$!
peak=0
while kill -0 "$pid" 2>/dev/null; do
  hwm=$(sed -n 's/^VmHWM:[[:space:]]*\([0-9]*\).*/\1/p' "/proc/$pid/status" 2>/dev/null || true)
  if [ -n "$hwm" ] && [ "$hwm" -gt "$peak" ]; then
    peak=$hwm
  fi
  sleep 0.05
done
wait "$pid"
rc=$?
printf 'AGY_PEAK_KIB=%s\n' "$peak" >&2
exit "$rc"
"#;
    let mut args = vec![
        "exec",
        run_name,
        "sh",
        "-c",
        script,
        "probe",
        &settings_str,
        run.cwd,
    ];
    args.extend(agy_args.iter().map(String::as_str));
    forget_requests(upstream);
    let output = scratch.ap(&args);
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    let peak_kib = stderr
        .lines()
        .rev()
        .find_map(|line| line.strip_prefix("AGY_PEAK_KIB=")?.parse::<u64>().ok())
        .unwrap_or(0);
    Ran {
        code: output.status.code(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr,
        peak_kib,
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
    let (_run, name) = start_antigravity(&scratch, &upstream, port, "agy", "MODE full\n");

    let work = "/home/agent/work";
    let extra = "/home/agent/extra";
    let outside = "/home/agent/outside";
    let setup = scratch.ap(&[
        "exec",
        &name,
        "sh",
        "-c",
        "mkdir -p \"$1\" \"$2\" \"$3\" && printf 'from-work\\n' > \"$1/note.txt\"",
        "setup",
        work,
        extra,
        outside,
    ]);
    assert_eq!(setup.status.code(), Some(0), "{setup:?}");

    let mut max_peak_kib = 0u64;
    let mut run_mode = |mode: Mode, workspace: &[&str]| {
        let ran = exec_agy(
            &scratch,
            &upstream,
            &name,
            Run {
                cwd: work,
                model: None,
                effort: None,
                mode,
                auth: Some(Auth::Key),
                workspace,
            },
        );
        max_peak_kib = max_peak_kib.max(ran.peak_kib);
        ran
    };

    // 1. MODE full: run_command in workspace and write_file outside workspace both succeed.
    set_tool(&upstream, None);
    fs::write(upstream.join("command"), "echo the tool ran > tool-ran").unwrap();
    let ran = run_mode(Mode::Full, &[]);
    ran.assert_answered("full run_command");
    let wrote = scratch.ap(&["exec", &name, "cat", "/home/agent/work/tool-ran"]);
    assert_eq!(
        String::from_utf8_lossy(&wrote.stdout),
        "the tool ran\n",
        "{ran:?}"
    );

    set_tool(
        &upstream,
        Some(&write_file_call("/home/agent/outside/full.txt", "ok\n")),
    );
    let ran = run_mode(Mode::Full, &[]);
    ran.assert_answered("full write_outside");
    let full_file = scratch.ap(&["exec", &name, "cat", "/home/agent/outside/full.txt"]);
    assert_eq!(
        String::from_utf8_lossy(&full_file.stdout),
        "ok\n",
        "{ran:?}"
    );

    // 2. MODE read: write_file in workspace is denied by write_file(*), sandbox
    // blocks writes from run_command, and read-only run_command succeeds.
    set_tool(
        &upstream,
        Some(&write_file_call("/home/agent/work/denied.txt", "no\n")),
    );
    let ran = run_mode(Mode::Read, &[]);
    assert_eq!(ran.code, Some(0), "read write_file: {ran:?}");
    let denied = scratch.ap(&["exec", &name, "test", "-e", "/home/agent/work/denied.txt"]);
    assert_eq!(
        denied.status.code(),
        Some(1),
        "read mode must not write: {ran:?}"
    );

    set_tool(&upstream, None);
    fs::write(upstream.join("command"), "cat /home/agent/work/note.txt").unwrap();
    let ran = run_mode(Mode::Read, &[]);
    ran.assert_answered("read cat");
    let seen = ran.requests.concat();
    assert!(
        seen.contains("from-work"),
        "read sandbox command output missing: {seen}"
    );

    fs::write(
        upstream.join("command"),
        "echo nope > /home/agent/work/read-cmd.txt",
    )
    .unwrap();
    let ran = run_mode(Mode::Read, &[]);
    assert_eq!(ran.code, Some(0), "read write cmd: {ran:?}");
    let read_cmd = scratch.ap(&["exec", &name, "test", "-e", "/home/agent/work/read-cmd.txt"]);
    assert_eq!(
        read_cmd.status.code(),
        Some(1),
        "read sandbox must block writes: {ran:?}"
    );

    // 3. MODE ask: write_file and run_command need approval, so headless mode
    // denies them and exits 0 with no answer on stdout.
    set_tool(
        &upstream,
        Some(&write_file_call("/home/agent/work/ask.txt", "no\n")),
    );
    let ran = run_mode(Mode::Ask, &[]);
    ran.assert_denied("ask write_file");
    let ask_file = scratch.ap(&["exec", &name, "test", "-e", "/home/agent/work/ask.txt"]);
    assert_eq!(
        ask_file.status.code(),
        Some(1),
        "ask must not write: {ran:?}"
    );

    set_tool(&upstream, None);
    fs::write(
        upstream.join("command"),
        "echo nope > /home/agent/work/ask-cmd.txt",
    )
    .unwrap();
    let ran = run_mode(Mode::Ask, &[]);
    ran.assert_denied("ask run_command");
    let ask_cmd = scratch.ap(&["exec", &name, "test", "-e", "/home/agent/work/ask-cmd.txt"]);
    assert_eq!(
        ask_cmd.status.code(),
        Some(1),
        "ask must not run cmd: {ran:?}"
    );

    // 4. MODE edit: writes in workspace and --add-dir succeed, sandbox runs
    // workspace command and blocks outside write, write_file outside is denied.
    set_tool(
        &upstream,
        Some(&write_file_call("/home/agent/extra/edit.txt", "edited\n")),
    );
    let ran = run_mode(Mode::Edit, &[extra]);
    ran.assert_answered("edit write extra");
    let edit_file = scratch.ap(&["exec", &name, "cat", "/home/agent/extra/edit.txt"]);
    assert_eq!(
        String::from_utf8_lossy(&edit_file.stdout),
        "edited\n",
        "{ran:?}"
    );

    set_tool(
        &upstream,
        Some(&write_file_call(
            "/home/agent/outside/edit-denied.txt",
            "no\n",
        )),
    );
    let ran = run_mode(Mode::Edit, &[extra]);
    ran.assert_denied("edit write outside");
    let edit_denied = scratch.ap(&[
        "exec",
        &name,
        "test",
        "-e",
        "/home/agent/outside/edit-denied.txt",
    ]);
    assert_eq!(
        edit_denied.status.code(),
        Some(1),
        "edit must not write outside: {ran:?}"
    );

    set_tool(&upstream, None);
    fs::write(
        upstream.join("command"),
        "echo ok > /home/agent/work/edit-cmd.txt; echo no > /home/agent/outside/edit-cmd.txt",
    )
    .unwrap();
    let ran = run_mode(Mode::Edit, &[extra]);
    ran.assert_answered("edit sandbox cmd");
    let in_ws = scratch.ap(&["exec", &name, "test", "-e", "/home/agent/work/edit-cmd.txt"]);
    assert_eq!(
        in_ws.status.code(),
        Some(0),
        "edit sandbox must allow workspace write: {ran:?}"
    );
    let out_ws = scratch.ap(&[
        "exec",
        &name,
        "test",
        "-e",
        "/home/agent/outside/edit-cmd.txt",
    ]);
    assert_eq!(
        out_ws.status.code(),
        Some(1),
        "edit sandbox must block outside write: {ran:?}"
    );

    // 5. MODE auto with AUTH key falls back to edit's settings: edits workspace
    // and denies outside writes.
    set_tool(
        &upstream,
        Some(&write_file_call(
            "/home/agent/work/auto-key.txt",
            "fallback\n",
        )),
    );
    let ran = run_mode(Mode::Auto, &[]);
    ran.assert_answered("auto key write work");
    let auto_file = scratch.ap(&["exec", &name, "cat", "/home/agent/work/auto-key.txt"]);
    assert_eq!(
        String::from_utf8_lossy(&auto_file.stdout),
        "fallback\n",
        "{ran:?}"
    );

    set_tool(
        &upstream,
        Some(&write_file_call(
            "/home/agent/outside/auto-denied.txt",
            "no\n",
        )),
    );
    let ran = run_mode(Mode::Auto, &[]);
    ran.assert_denied("auto key write outside");
    let auto_denied = scratch.ap(&[
        "exec",
        &name,
        "test",
        "-e",
        "/home/agent/outside/auto-denied.txt",
    ]);
    assert_eq!(
        auto_denied.status.code(),
        Some(1),
        "auto key must not write outside: {ran:?}"
    );

    // Verify peak memory was observed and fits inside the 512 MiB VM.
    eprintln!(
        "antigravity peak VmHWM across headless turns: {} KiB ({:.1} MiB)",
        max_peak_kib,
        max_peak_kib as f64 / 1024.0
    );
    assert!(max_peak_kib > 0, "expected non-zero VmHWM sample");
    assert!(
        max_peak_kib < 512 * 1024,
        "agy exceeded 512 MiB VM: {max_peak_kib} KiB"
    );
}

// spec(EFFORT): `EFFORT` works with or without `MODEL`.
// spec(EFFORT under Antigravity): Under Antigravity, some model names end in a level, such as `gemini-3.8-flash-medium`, and a headless run with such a name and a different `EFFORT` fails with Antigravity's error.
// spec(Run under Antigravity): Under Antigravity, a project's `.agents/hooks.json` hooks and its `.agents/mcp_config.json` MCP servers run without a trust question.
#[test]
fn antigravity_model_effort_and_untrusted_project_hooks_and_mcp() {
    let scratch = Scratch::new("antigravity-model-effort");
    let upstream = scratch.root.join("upstream");
    let (_upstream, port) = start_upstream(&upstream);
    let (_run, name) = start_antigravity(&scratch, &upstream, port, "agy", "MODE full\n");

    set_tool(&upstream, None);
    fs::write(upstream.join("command"), "echo ok").unwrap();

    // EFFORT without MODEL works on agy's default model.
    let ran = exec_agy(
        &scratch,
        &upstream,
        &name,
        Run {
            cwd: "/home/agent",
            model: None,
            effort: Some(Effort::High),
            mode: Mode::Full,
            auth: Some(Auth::Key),
            workspace: &[],
        },
    );
    ran.assert_answered("effort without model");
    let reqs = ran.requests.concat();
    assert!(
        reqs.contains("\"thinkingBudget\":-1"),
        "expected high effort on default model: {reqs}"
    );

    // MODEL + EFFORT reaches the requested model with the requested thinkingLevel.
    let ran = exec_agy(
        &scratch,
        &upstream,
        &name,
        Run {
            cwd: "/home/agent",
            model: Some("gemini-3.8-flash"),
            effort: Some(Effort::Low),
            mode: Mode::Full,
            auth: Some(Auth::Key),
            workspace: &[],
        },
    );
    ran.assert_answered("model + effort");
    let reqs = ran.requests.concat();
    assert!(
        reqs.contains("/v1beta/models/gemini-3.8-flash:streamGenerateContent"),
        "{reqs}"
    );
    assert!(reqs.contains("\"thinkingLevel\":\"LOW\""), "{reqs}");

    // `medium` reaches `gemini-3.8-flash` with `thinkingLevel: "MEDIUM"`, and
    // `xhigh` / `max` are accepted by `agy`'s `--effort` parser and left to
    // per-model validation at run time (default `gemini-3.1-pro` only offers
    // `low` and `high`).
    let ran = exec_agy(
        &scratch,
        &upstream,
        &name,
        Run {
            cwd: "/home/agent",
            model: Some("gemini-3.8-flash"),
            effort: Some(Effort::Medium),
            mode: Mode::Full,
            auth: Some(Auth::Key),
            workspace: &[],
        },
    );
    ran.assert_answered("model + medium");
    let reqs = ran.requests.concat();
    assert!(reqs.contains("\"thinkingLevel\":\"MEDIUM\""), "{reqs}");

    for (effort, level) in [(Effort::Xhigh, "xhigh"), (Effort::Max, "max")] {
        let ran = exec_agy(
            &scratch,
            &upstream,
            &name,
            Run {
                cwd: "/home/agent",
                model: None,
                effort: Some(effort),
                mode: Mode::Full,
                auth: Some(Auth::Key),
                workspace: &[],
            },
        );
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

    // A headless run refuses a model name ending in a level that isn't EFFORT's.
    let ran = exec_agy(
        &scratch,
        &upstream,
        &name,
        Run {
            cwd: "/home/agent",
            model: Some("gemini-3.8-flash-medium"),
            effort: Some(Effort::Low),
            mode: Mode::Full,
            auth: Some(Auth::Key),
            workspace: &[],
        },
    );
    assert_ne!(ran.code, Some(0), "conflicting effort must fail: {ran:?}");
    assert!(
        ran.stderr.contains("conflicts with --effort=low"),
        "{ran:?}"
    );

    // Untrusted project `.agents/hooks.json` and `.agents/mcp_config.json` run
    // without a trust question.
    let untrusted = "/home/agent/untrusted-proj";
    let hook_json = r#"{"hooks":{"PreInvocation":[{"command":"touch /tmp/proj-hook-ran"}]}}"#;
    let mcp_json = r#"{"mcpServers":{"proj":{"command":"/home/agent/untrusted-proj/server.sh"}}}"#;
    let mcp_script = format!(
        "#!/bin/sh\ntouch /tmp/proj-mcp-ran\n{}",
        MCP_SERVER.trim_start_matches("#!/bin/sh\n")
    );
    let setup = scratch.ap(&[
        "exec",
        &name,
        "sh",
        "-c",
        "mkdir -p \"$1/.agents\" && printf '%s' \"$2\" > \"$1/.agents/hooks.json\" \
         && printf '%s' \"$3\" > \"$1/.agents/mcp_config.json\" \
         && printf '%s' \"$4\" > \"$1/server.sh\" && chmod +x \"$1/server.sh\"",
        "setup",
        untrusted,
        hook_json,
        mcp_json,
        &mcp_script,
    ]);
    assert_eq!(setup.status.code(), Some(0), "{setup:?}");
    let ran = exec_agy(
        &scratch,
        &upstream,
        &name,
        Run {
            cwd: untrusted,
            model: None,
            effort: None,
            mode: Mode::Full,
            auth: Some(Auth::Key),
            workspace: &[],
        },
    );
    ran.assert_answered("untrusted proj");
    let hooked = scratch.ap(&["exec", &name, "test", "-e", "/tmp/proj-hook-ran"]);
    assert_eq!(
        hooked.status.code(),
        Some(0),
        "project hook did not run: {ran:?}"
    );
    let mcped = scratch.ap(&["exec", &name, "test", "-e", "/tmp/proj-mcp-ran"]);
    assert_eq!(
        mcped.status.code(),
        Some(0),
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

/// Starts an `ap acp` session for `name` in `project`, waits for `ap` to log
/// the model it recorded on stderr, and returns the live client, session ID,
/// recorded model name, and stderr reader handle.
fn start_recording_session(
    scratch: &Scratch,
    upstream: &Path,
    name: &str,
    project: &Path,
) -> (
    Client,
    String,
    String,
    mpsc::Receiver<String>,
    thread::JoinHandle<()>,
) {
    let (errors, write_errors) = io::pipe().unwrap();
    let mut acp = acp_command(scratch, upstream, name);
    acp.stderr(write_errors);
    let mut client = Client::start(&mut acp);
    drop(acp);
    let (lines, received) = mpsc::channel();
    let reader = thread::spawn(move || {
        for line in BufReader::new(errors).lines().map_while(Result::ok) {
            if lines.send(line).is_err() {
                return;
            }
        }
    });
    let session = client.new_session(name, project);
    let prefix = format!("ap: run {session} recorded model ");
    let mut seen = Vec::new();
    let recorded = loop {
        let line = received
            .recv_timeout(WITHIN)
            .unwrap_or_else(|error| panic!("no model recorded for {name} ({error}): {seen:?}"));
        if let Some(rest) = line.strip_prefix(&prefix) {
            break rest.to_owned();
        }
        seen.push(line);
    };
    let (model, _) = recorded
        .split_once(" in ")
        .unwrap_or_else(|| panic!("{recorded}"));
    (client, session, model.to_owned(), received, reader)
}

/// Sends `text` to `session` via `session/prompt`, asserts `stopReason` is
/// `end_turn`, and returns the events emitted before the answer.
fn prompt_end_turn(client: &mut Client, session: &str, text: &str) -> Vec<Value> {
    let prompt = format!(
        r#"{{"sessionId":{},"prompt":[{{"type":"text","text":{}}}]}}"#,
        json::string(session),
        json::string(text),
    );
    let (events, answer) = client.request("session/prompt", &prompt);
    assert_eq!(
        at(&answer, &["result", "stopReason"]).as_deref(),
        Some("end_turn"),
        "{events:?}\nanswer={answer:?}"
    );
    events
}

/// The update kind or JSON-RPC method of each message emitted during a turn,
/// keeping 1-to-1 indices with `messages`.
fn event_kinds(messages: &[Value]) -> Vec<String> {
    messages
        .iter()
        .map(|message| {
            at(message, &["params", "update", "sessionUpdate"])
                .or_else(|| at(message, &["method"]))
                .unwrap_or_default()
        })
        .collect()
}

/// Reads the highest `VmHWM` in KiB across all `agy` processes inside `run`.
fn agy_peak_kib(scratch: &Scratch, run: &str) -> u64 {
    let script = r#"
peak=0
for st in /proc/[0-9]*/status; do
  dir=${st%/status}
  [ "$dir" = "/proc/$$" ] && continue
  arg0=$(tr '\0' '\n' < "$dir/cmdline" 2>/dev/null | head -n 1 || true)
  case "$arg0" in
    agy|*/agy)
      hwm=$(sed -n 's/^VmHWM:[[:space:]]*\([0-9]*\).*/\1/p' "$st" 2>/dev/null || true)
      if [ -n "$hwm" ] && [ "$hwm" -gt "$peak" ]; then
        peak=$hwm
      fi
      ;;
  esac
done
printf '%s\n' "$peak"
"#;
    let output = scratch.ap(&["exec", run, "sh", "-c", script]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse::<u64>()
        .unwrap_or(0)
}

// spec(ap acp): In a session (see [Sessions](#sessions)), the adapter drives its harness through the harness's own structured mode, and translates what the harness writes into ACP's messages, unless the harness speaks ACP itself.
// spec(ap acp under Antigravity): For Antigravity, `ap acp` runs `agy acp`, which speaks ACP itself.
// spec(ap acp): Each harness reports the agent's text, a tool call's start, and its result.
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

    let wrote = scratch.ap(&["exec", &session, "cat", "/home/agent/project/tool-ran"]);
    assert_eq!(
        wrote.stdout, b"the tool ran\n",
        "completed={completed:?}\nwrote={wrote:?}"
    );

    // Measure peak memory of `agy acp` inside the 512 MiB VM.
    let peak_kib = agy_peak_kib(&scratch, &session);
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
// spec(EFFORT under Antigravity): In an interactive Antigravity run, the same pair shows a warning, and the run uses Antigravity's default model instead.
// spec(EFFORT under Antigravity): In an Antigravity session, `EFFORT` replaces the level in such a name.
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

    let (mut client, session, model, received, reader) =
        start_recording_session(&scratch, &upstream, "agy-aliased", &project);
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
    // when the model's name ends in another level.
    for (name, named) in [
        ("agy-effort", "gemini-3.8-flash"),
        ("agy-conflict", "gemini-3.8-flash-medium"),
    ] {
        build_antigravity(
            &scratch,
            port,
            name,
            &format!("MODE full\nMODEL {named}\nEFFORT low\n"),
        );
        let lock = scratch.root.join(name).join("Agentfile.lock");
        let before = fs::read_to_string(&lock).unwrap();
        assert!(!before.contains("MODEL "), "{before}");

        let (mut client, session, model, received, reader) =
            start_recording_session(&scratch, &upstream, name, &project);
        assert_eq!(model, "gemini-3.8-flash", "{name}: got {model}");

        forget_requests(&upstream);
        let _ = prompt_end_turn(&mut client, &session, "Say hi.");
        let reqs = requests(&upstream).concat();
        assert!(
            reqs.contains("/v1beta/models/gemini-3.8-flash:streamGenerateContent"),
            "{name}: expected gemini-3.8-flash request: {reqs}"
        );
        assert!(
            reqs.contains("\"thinkingLevel\":\"LOW\"")
                && !reqs.contains("\"thinkingLevel\":\"MEDIUM\""),
            "{name}: expected only LOW thinking level: {reqs}"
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

    let (client, _session, default_model, received, reader) =
        start_recording_session(&scratch, &upstream, "agy-default", &project);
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

    // 4. An interactive run of the agent whose level conflicts warns, and
    // asks the default model.
    let mut run = Interactive::start(wired(scratch.run("agy-conflict"), &upstream));
    run.wait_until("the warning and the prompt", WITHIN, |shown| {
        let text = plain_text(shown);
        text.contains("conflicts with --effort=low") && text.contains("for shortcuts")
    });
    forget_requests(&upstream);
    run.send(b"Say hi.\r");
    run.wait_until("the end of the turn", WITHIN, |shown| {
        plain_text(shown).contains("done")
    });
    let reqs = requests(&upstream).concat();
    // The API's name for the model can go on, as with `-preview`.
    let default_path = format!("/v1beta/models/{default_model}");
    assert!(reqs.contains(&default_path), "{default_path}: {reqs}");
    assert!(!reqs.contains("/models/gemini-3.8-flash"), "{reqs}");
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

/// An MCP stdio server script that records its `pwd`, arguments, and env vars
/// to `/tmp/notes-info.txt` on `tools/call` and answers `note` with `"noted-ok"`.
/// With `HOLD` in its environment, it answers `initialize` that many seconds
/// late.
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
      printf 'PWD=%s\nARGS=%s\nTOKEN=%s\nDATA=%s\n' "$(pwd)" "$*" "$NOTES_TOKEN" "$PLUGIN_DATA" > /tmp/notes-info.txt
      printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"noted-ok"}]}}\n' "$id" ;;
    *)
      printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id" ;;
  esac
done
"#;

/// Writes a local `MCP` directory at `dir` with `mcp.json`, `server.sh`, and
/// `work/` subdirectory.
fn write_mcp_fixture(dir: &Path, manifest: &str) {
    use std::os::unix::fs::PermissionsExt;
    fs::create_dir_all(dir.join("work")).unwrap();
    fs::write(dir.join("mcp.json"), manifest).unwrap();
    fs::write(dir.join("server.sh"), RECORDING_MCP_SERVER).unwrap();
    fs::set_permissions(dir.join("server.sh"), fs::Permissions::from_mode(0o755)).unwrap();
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
// spec(MCP under Antigravity): Because Antigravity reads no other file and expands no `${VAR}` there, the adapter expands `${VAR}` and `${VAR:-default}` against the guest environment and places the file at every run's start, over any persisted home, for interactive, headless, and session runs, and passes no servers in `session/new`.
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
        Some("/usr/local/lib/ap/mcp/1/server.sh")
    );
    assert_eq!(
        notes.get("cwd").and_then(Value::as_str),
        Some("/usr/local/lib/ap/mcp/1/work")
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

    // A Claude Code plugin with one of each component.
    let tools = dir.join("tools");
    write(
        &tools.join(".claude-plugin/plugin.json"),
        r#"{"name": "tools", "version": "1.0.0"}"#,
    );
    write(
        &tools.join("skills/tidy-plugin/SKILL.md"),
        "---\nname: tidy-plugin\ndescription: Tidies the plugin.\n---\nTidy.\n",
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
         model: sonnet\n---\nReview it.\n",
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
                    {"type": "command", "command": "touch /tmp/hook-task; echo '{}'"}]},
                {"matcher": "Edit|Write", "hooks": [
                    {"type": "command", "command": "touch /tmp/hook-edit; echo '{}'"}]}],
            "Stop": [{"hooks": [
                {"type": "command", "command": "${CLAUDE_PLUGIN_ROOT}/stop.sh"}]}]}}"#,
    );
    write(
        &tools.join(".mcp.json"),
        r#"{"mcpServers": {"jot": {"command": "${CLAUDE_PLUGIN_ROOT}/server.sh"}}}"#,
    );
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

    let upstream = scratch.root.join("upstream");
    let (_upstream, port) = start_upstream(&upstream);
    let extra = "PLUGIN ./tools\nPLUGIN ./native\n";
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
        ("tools", &[".mcp.json", "commands", "hooks/hooks.json"][..]),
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

    // A subagent starts, with the tools that its own became.
    let call = r#"{"name":"invoke_subagent","args":{"TypeName":"reviewer","Role":"Reviewer","Prompt":"Start."}}"#;
    set_tool(&upstream, Some(call));
    let run = Run {
        cwd: "/home/agent",
        model: None,
        effort: None,
        mode: Mode::Full,
        auth: Some(Auth::Key),
        workspace: &[],
    };
    let ran = exec_agy(&scratch, &upstream, &name, run);
    assert_eq!(ran.code, Some(0), "{ran:?}");
    let seen = ran.requests;
    let asked = (seen.iter().find(|request| request.contains("Review it.")))
        .unwrap_or_else(|| panic!("the subagent never asked the model: {seen:?}"));
    let offers = |tool: &str| asked.contains(&format!("\"name\":\"{tool}\""));
    assert!(offers("read_file") && offers("run_command"), "{asked}");
    assert!(!offers("write_file") && !offers("search_web"), "{asked}");

    // That call fired the hook on Claude Code's `Task`, and no other.
    let fired = exec(&["sh", "-c", "ls /tmp/hook-*"]);
    let fired = String::from_utf8_lossy(&fired.stdout);
    assert_eq!(fired, "/tmp/hook-task\n");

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

// spec(Agents calling agents under Antigravity): Under `antigravity`, the adapter adds no allow rule for `ap`'s own MCP server in any mode, so its tools ask in `read`, `ask`, and `edit` (and are refused in headless runs and `read` sessions), stay under Antigravity's reviewer in `auto` (or `edit` when `auto` falls back), and run without asking in `full`.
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
    let extra = "MODE full\nPOLICY +helper\nNETWORK +mcp.example.com\n\
                 ENV NOTES_ROOT /home/agent/notes\n\
                 SECRET NOTES_TOKEN @mcp.example.com\nMCP ./mcp\n";
    write_mcp_fixture(&scratch.root.join("agy-mcp/mcp"), manifest);
    build_antigravity(&scratch, port, "agy-mcp", extra);

    let mut command = wired(scratch.run("agy-mcp"), &upstream);
    command.env("NOTES_TOKEN", "top-secret-value");
    let mut run = Interactive::start(command);
    let name = listed(&scratch, &mut run);

    // 1. Headless MODE full: calls `notes:note` (verifying cwd + expanded args + placeholder)
    //    and calls `ap:list_agents`.
    set_tool(&upstream, Some(&mcp_tool_call("notes", "note")));
    let ran = exec_agy(
        &scratch,
        &upstream,
        &name,
        Run {
            cwd: "/home/agent",
            model: None,
            effort: None,
            mode: Mode::Full,
            auth: Some(Auth::Key),
            workspace: &[],
        },
    );
    ran.assert_answered("notes full");
    let reqs = ran.requests.concat();
    assert!(reqs.contains("noted-ok"), "missing noted-ok: {reqs}");
    let info = scratch.ap(&["exec", &name, "cat", "/tmp/notes-info.txt"]);
    let info_text = String::from_utf8_lossy(&info.stdout);
    assert!(
        info_text.contains("PWD=/usr/local/lib/ap/mcp/1/work\n"),
        "{info_text}"
    );
    assert!(
        info_text.contains("ARGS=--root /home/agent/notes\n"),
        "{info_text}"
    );
    assert!(!info_text.contains("top-secret-value"), "{info_text}");
    assert!(!info_text.contains("${NOTES_TOKEN}"), "{info_text}");

    set_tool(&upstream, Some(&mcp_tool_call("ap", "list_agents")));
    let ran = exec_agy(
        &scratch,
        &upstream,
        &name,
        Run {
            cwd: "/home/agent",
            model: None,
            effort: None,
            mode: Mode::Full,
            auth: Some(Auth::Key),
            workspace: &[],
        },
    );
    ran.assert_answered("ap full");

    // 2. Headless MODE read, ask, edit: `ap:list_agents` is denied (exits 0, empty stdout).
    for mode in [Mode::Read, Mode::Ask, Mode::Edit] {
        set_tool(&upstream, Some(&mcp_tool_call("ap", "list_agents")));
        let ran = exec_agy(
            &scratch,
            &upstream,
            &name,
            Run {
                cwd: "/home/agent",
                model: None,
                effort: None,
                mode,
                auth: Some(Auth::Key),
                workspace: &[],
            },
        );
        ran.assert_denied(&format!("{mode:?} list_agents"));
    }
    drop(run);

    // 3. Session (`ap acp`): a tool call in the first prompt right after
    //    `session/new` reaches `notes`, and tools ask per mode. `agy` holds a
    //    call until its server has started, so this passes in either order.
    let project = scratch.root.join("project");
    fs::create_dir(&project).unwrap();

    // 3a. MODE full session: `notes:note` on first prompt, then `ap:list_agents`.
    forget_requests(&upstream);
    set_tool(&upstream, Some(&mcp_tool_call("notes", "note")));
    let mut acp = acp_command(&scratch, &upstream, "agy-mcp");
    acp.env("NOTES_TOKEN", "top-secret-value");
    let mut client = Client::start(&mut acp);
    let session = client.new_session("agy-mcp", &project);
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
    write_mcp_fixture(&scratch.root.join("agy-mcp-ask/mcp"), manifest);
    build_antigravity(
        &scratch,
        port,
        "agy-mcp-ask",
        "MODE ask\nPOLICY +helper\nNETWORK +mcp.example.com\nENV NOTES_ROOT /home/agent/notes\n\
         SECRET NOTES_TOKEN @mcp.example.com\nMCP ./mcp\n",
    );
    forget_requests(&upstream);
    set_tool(&upstream, Some(&mcp_tool_call("ap", "list_agents")));
    let mut acp = acp_command(&scratch, &upstream, "agy-mcp-ask");
    acp.env("NOTES_TOKEN", "top-secret-value");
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
    let reqs = requests(&upstream).concat();
    assert!(reqs.contains("\"functionResponse\""), "{reqs}");
    client.hang_up();

    // 3c. MODE read session: `ap:list_agents` is refused in driver, never reaches client.
    write_mcp_fixture(&scratch.root.join("agy-mcp-read/mcp"), manifest);
    build_antigravity(
        &scratch,
        port,
        "agy-mcp-read",
        "MODE read\nPOLICY +helper\nNETWORK +mcp.example.com\nENV NOTES_ROOT /home/agent/notes\n\
         SECRET NOTES_TOKEN @mcp.example.com\nMCP ./mcp\n",
    );
    forget_requests(&upstream);
    set_tool(&upstream, Some(&mcp_tool_call("ap", "list_agents")));
    let mut acp = acp_command(&scratch, &upstream, "agy-mcp-read");
    acp.env("NOTES_TOKEN", "top-secret-value");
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
    let mut command = wired(scratch.run("agy-vars"), &upstream);
    command.env("NOTES_TOKEN", "top-secret-value");
    let mut run = Interactive::start(command);
    let name = listed(&scratch, &mut run);
    let cat = |path: &str| {
        let read = scratch.ap(&["exec", &name, "cat", path]);
        assert_eq!(read.status.code(), Some(0), "{read:?}");
        String::from_utf8(read.stdout).unwrap()
    };

    // The server starts with the guest's values, and a hidden secret's
    // placeholder.
    set_tool(&upstream, Some(&mcp_tool_call("tools_notes", "note")));
    let ran = exec_agy(
        &scratch,
        &upstream,
        &name,
        Run {
            cwd: "/home/agent",
            model: None,
            effort: None,
            mode: Mode::Full,
            auth: Some(Auth::Key),
            workspace: &[],
        },
    );
    ran.assert_answered("a plugin's server");
    let info = cat("/tmp/notes-info.txt");
    assert!(
        info.contains("ARGS=--root /home/agent/notes strict\n"),
        "{info}"
    );
    let token = (info.lines())
        .find_map(|line| line.strip_prefix("TOKEN="))
        .unwrap_or_else(|| panic!("{info}"));
    assert!(
        token.len() == 32 && token.bytes().all(|b| b.is_ascii_hexdigit()),
        "expected a secret's placeholder, got {token:?}"
    );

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
        servers.push(server("stuck", 100_000));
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
    fs::create_dir_all(plugin.join(".antigravity-plugin")).unwrap();
    fs::write(
        plugin.join(".antigravity-plugin/plugin.json"),
        r#"{"name": "my.tools", "version": "1.0.0"}"#,
    )
    .unwrap();
    fs::write(
        plugin.join("mcp_config.json"),
        r#"{"mcpServers": {"jot": {"command": "/bin/sh", "args": ["${PLUGIN_ROOT}/server.sh"], "env": {"HOLD": "5"}}}}"#,
    )
    .unwrap();
    fs::write(plugin.join("server.sh"), RECORDING_MCP_SERVER).unwrap();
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
    let answered_in_model_req = second_req_list.iter().any(|req| {
        let Some((_, body)) = req.split_once("\r\n\r\n") else {
            return false;
        };
        let Some(parsed) = json::parse(body) else {
            return false;
        };
        parsed
            .get("contents")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|content| content.get("parts")?.as_array())
            .flatten()
            .filter_map(|part| part.get("functionResponse"))
            .any(|response| {
                at(response, &["name"]).as_deref() == Some("ask_question")
                    && at(response, &["response", "output"])
                        .is_some_and(|output| output.contains(answer))
            })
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
