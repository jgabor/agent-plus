//! Real Antigravity (`agy`) in a guest, with no credentials: a static `ap`
//! builds an agent from Google's release, and `agy` runs headless turns
//! against the fake Gemini model in `fake-upstream`, and shows its settings
//! offline through `/config` with a dummy key.

#![cfg(target_os = "linux")]

use std::fs;
use std::io::{self, BufRead, BufReader};
use std::path::Path;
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
    let mut command = scratch.run(name);
    command
        .env("SSL_CERT_FILE", upstream.join("ca.pem"))
        .env("UPSTREAM", "unused")
        .env("GEMINI_API_KEY", FAKE_KEY);
    let mut run = Interactive::start(command);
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

/// Writes `mode_settings` to `/tmp/probe-mode.json` inside the running VM
/// `run_name` and runs `agy` headless with the adapter's arguments, returning
/// `(exit_code, stdout, stderr, peak_rss_kib)`.
fn exec_agy(scratch: &Scratch, run_name: &str, run: Run<'_>) -> (Option<i32>, String, String, u64) {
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
    let output = scratch.ap(&args);
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    let peak_kib = stderr
        .lines()
        .rev()
        .find_map(|line| line.strip_prefix("AGY_PEAK_KIB=")?.parse::<u64>().ok())
        .unwrap_or(0);
    (output.status.code(), stdout, stderr, peak_kib)
}

// spec(MODE): | `read` | reads and explores, and doesn't edit. In an interactive Claude Code run, approving its plan lets it start editing, and in an interactive Antigravity run, approving a command outside its sandbox lets that command edit. In an Antigravity session, `ap` refuses each tool call that Antigravity asks about, such as an edit, a command, or a read outside its workspace, which ends the turn. Antigravity doesn't ask before an edit under `/tmp`, or `$TMPDIR` when it is set, so that session can still change a share there | `plan` | `read-only` sandbox, approval `never` | `default`, the sandbox, `proceed-in-sandbox`, and a deny rule `write_file(*)`. In a session, only `default` | The `plan` agent. `read`, `glob`, `grep`, and `question` are allowed, a policy denies `edit`, and every other action asks |
// spec(MODE): | `ask` | reads, and asks before anything else. Antigravity doesn't ask before an edit under `/tmp`, or `$TMPDIR` when it is set, so it can change a share there | `default` | `read-only` sandbox, approval `on-request` | `default` | The `build` agent. `read`, `glob`, `grep`, and `question` are allowed, and every other action asks |
// spec(MODE): | `edit` | also edits files in its workspace. Claude Code asks before commands other than common file operations. Codex runs commands inside its sandbox and asks before leaving it. So does Antigravity, except in a session, where it asks before each command. OpenCode asks before every command | `acceptEdits` | `workspace-write` sandbox, approval `on-request` | `accept-edits`, the sandbox, `proceed-in-sandbox`, and an allow rule `write_file(<directory>)` for each directory of the workspace. In a session, `accept-edits`, with no sandbox | As `ask`, with `edit` allowed in the workspace |
// spec(MODE): | `auto` | runs without routine prompts. The harness's own reviewer checks actions beyond reads and workspace edits (Claude Code) or beyond the sandbox (Codex and Antigravity). OpenCode has no reviewer and no sandbox, so it is close to `full`, and the VM is the boundary | `auto` | `workspace-write` sandbox, approval `on-request`, reviewer `auto_review` | `auto`. Where the locked version refuses it with the `AUTH` method, `edit`'s settings, with a build warning | The `build` agent, with OpenCode's own default rules, which allow every action, except that reading a `.env` file asks |
// spec(MODE): | `full` | skips permission prompts and the harness's checks, except the few actions the harness never auto-approves. The VM is the boundary | `bypassPermissions` | `--dangerously-bypass-approvals-and-sandbox` | `--dangerously-skip-permissions` | Every action allowed, `.env` files included, and `--auto` on a headless run |
// spec(MODE): In a headless Antigravity run, a tool call that needs approval is denied, and the run exits 0 with no answer.
// spec(MODE): Antigravity's `read`, `edit`, and `auto` modes rely on Antigravity's own sandbox, so the guest kernel has to support that sandbox.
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

    let run_mode = |mode: Mode, workspace: &[&str]| {
        exec_agy(
            &scratch,
            &name,
            Run {
                cwd: work,
                model: None,
                effort: None,
                mode,
                auth: Some(Auth::Key),
                workspace,
            },
        )
    };
    let mut max_peak_kib = 0u64;

    // 1. MODE full: run_command in workspace and write_file outside workspace both succeed.
    set_tool(&upstream, None);
    fs::write(upstream.join("command"), "echo the tool ran > tool-ran").unwrap();
    let (code, stdout, stderr, peak) = run_mode(Mode::Full, &[]);
    max_peak_kib = max_peak_kib.max(peak);
    assert_eq!(code, Some(0), "full run_command: out={stdout} err={stderr}");
    assert!(
        stdout.contains("done"),
        "full run_command: out={stdout} err={stderr}"
    );
    let wrote = scratch.ap(&["exec", &name, "cat", "/home/agent/work/tool-ran"]);
    assert_eq!(
        String::from_utf8_lossy(&wrote.stdout),
        "the tool ran\n",
        "{stderr}"
    );

    set_tool(
        &upstream,
        Some(&write_file_call("/home/agent/outside/full.txt", "ok\n")),
    );
    let (code, stdout, stderr, peak) = run_mode(Mode::Full, &[]);
    max_peak_kib = max_peak_kib.max(peak);
    assert_eq!(
        code,
        Some(0),
        "full write_outside: out={stdout} err={stderr}"
    );
    assert!(
        stdout.contains("done"),
        "full write_outside: out={stdout} err={stderr}"
    );
    let full_file = scratch.ap(&["exec", &name, "cat", "/home/agent/outside/full.txt"]);
    assert_eq!(
        String::from_utf8_lossy(&full_file.stdout),
        "ok\n",
        "{stderr}"
    );

    // 2. MODE read: write_file in workspace is denied by write_file(*), sandbox
    // blocks writes from run_command, and read-only run_command succeeds.
    set_tool(
        &upstream,
        Some(&write_file_call("/home/agent/work/denied.txt", "no\n")),
    );
    let (code, stdout, stderr, peak) = run_mode(Mode::Read, &[]);
    max_peak_kib = max_peak_kib.max(peak);
    assert_eq!(code, Some(0), "read write_file: out={stdout} err={stderr}");
    let denied = scratch.ap(&["exec", &name, "test", "-e", "/home/agent/work/denied.txt"]);
    assert_eq!(
        denied.status.code(),
        Some(1),
        "read mode must not write: {stderr}"
    );

    forget_requests(&upstream);
    set_tool(&upstream, None);
    fs::write(upstream.join("command"), "cat /home/agent/work/note.txt").unwrap();
    let (code, stdout, stderr, peak) = run_mode(Mode::Read, &[]);
    max_peak_kib = max_peak_kib.max(peak);
    assert_eq!(code, Some(0), "read cat: out={stdout} err={stderr}");
    assert!(
        stdout.contains("done"),
        "read cat: out={stdout} err={stderr}"
    );
    let seen = requests(&upstream).concat();
    assert!(
        seen.contains("from-work"),
        "read sandbox command output missing: {seen}"
    );

    fs::write(
        upstream.join("command"),
        "echo nope > /home/agent/work/read-cmd.txt",
    )
    .unwrap();
    let (code, stdout, stderr, peak) = run_mode(Mode::Read, &[]);
    max_peak_kib = max_peak_kib.max(peak);
    assert_eq!(code, Some(0), "read write cmd: out={stdout} err={stderr}");
    let read_cmd = scratch.ap(&["exec", &name, "test", "-e", "/home/agent/work/read-cmd.txt"]);
    assert_eq!(
        read_cmd.status.code(),
        Some(1),
        "read sandbox must block writes: {stderr}"
    );

    // 3. MODE ask: write_file and run_command need approval, so headless mode
    // denies them and exits 0 with no answer on stdout.
    set_tool(
        &upstream,
        Some(&write_file_call("/home/agent/work/ask.txt", "no\n")),
    );
    let (code, stdout, stderr, peak) = run_mode(Mode::Ask, &[]);
    max_peak_kib = max_peak_kib.max(peak);
    assert_eq!(code, Some(0), "ask write_file: out={stdout} err={stderr}");
    assert_eq!(
        stdout.trim(),
        "",
        "ask denied tool must print no answer: out={stdout} err={stderr}"
    );
    let ask_file = scratch.ap(&["exec", &name, "test", "-e", "/home/agent/work/ask.txt"]);
    assert_eq!(
        ask_file.status.code(),
        Some(1),
        "ask must not write: {stderr}"
    );

    set_tool(&upstream, None);
    fs::write(
        upstream.join("command"),
        "echo nope > /home/agent/work/ask-cmd.txt",
    )
    .unwrap();
    let (code, stdout, stderr, peak) = run_mode(Mode::Ask, &[]);
    max_peak_kib = max_peak_kib.max(peak);
    assert_eq!(code, Some(0), "ask run_command: out={stdout} err={stderr}");
    assert_eq!(
        stdout.trim(),
        "",
        "ask denied cmd must print no answer: out={stdout} err={stderr}"
    );
    let ask_cmd = scratch.ap(&["exec", &name, "test", "-e", "/home/agent/work/ask-cmd.txt"]);
    assert_eq!(
        ask_cmd.status.code(),
        Some(1),
        "ask must not run cmd: {stderr}"
    );

    // 4. MODE edit: writes in workspace and --add-dir succeed, sandbox runs
    // workspace command and blocks outside write, write_file outside is denied.
    set_tool(
        &upstream,
        Some(&write_file_call("/home/agent/extra/edit.txt", "edited\n")),
    );
    let (code, stdout, stderr, peak) = run_mode(Mode::Edit, &[extra]);
    max_peak_kib = max_peak_kib.max(peak);
    assert_eq!(code, Some(0), "edit write extra: out={stdout} err={stderr}");
    assert!(
        stdout.contains("done"),
        "edit write extra: out={stdout} err={stderr}"
    );
    let edit_file = scratch.ap(&["exec", &name, "cat", "/home/agent/extra/edit.txt"]);
    assert_eq!(
        String::from_utf8_lossy(&edit_file.stdout),
        "edited\n",
        "{stderr}"
    );

    set_tool(
        &upstream,
        Some(&write_file_call(
            "/home/agent/outside/edit-denied.txt",
            "no\n",
        )),
    );
    let (code, stdout, stderr, peak) = run_mode(Mode::Edit, &[extra]);
    max_peak_kib = max_peak_kib.max(peak);
    assert_eq!(
        code,
        Some(0),
        "edit write outside: out={stdout} err={stderr}"
    );
    assert_eq!(
        stdout.trim(),
        "",
        "edit denied outside write must print no answer: {stdout}"
    );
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
        "edit must not write outside: {stderr}"
    );

    set_tool(&upstream, None);
    fs::write(
        upstream.join("command"),
        "echo ok > /home/agent/work/edit-cmd.txt; echo no > /home/agent/outside/edit-cmd.txt",
    )
    .unwrap();
    let (code, stdout, stderr, peak) = run_mode(Mode::Edit, &[extra]);
    max_peak_kib = max_peak_kib.max(peak);
    assert_eq!(code, Some(0), "edit sandbox cmd: out={stdout} err={stderr}");
    assert!(
        stdout.contains("done"),
        "edit sandbox cmd: out={stdout} err={stderr}"
    );
    let in_ws = scratch.ap(&["exec", &name, "test", "-e", "/home/agent/work/edit-cmd.txt"]);
    assert_eq!(
        in_ws.status.code(),
        Some(0),
        "edit sandbox must allow workspace write: {stderr}"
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
        "edit sandbox must block outside write: {stderr}"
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
    let (code, stdout, stderr, peak) = run_mode(Mode::Auto, &[]);
    max_peak_kib = max_peak_kib.max(peak);
    assert_eq!(
        code,
        Some(0),
        "auto key write work: out={stdout} err={stderr}"
    );
    assert!(
        stdout.contains("done"),
        "auto key write work: out={stdout} err={stderr}"
    );
    let auto_file = scratch.ap(&["exec", &name, "cat", "/home/agent/work/auto-key.txt"]);
    assert_eq!(
        String::from_utf8_lossy(&auto_file.stdout),
        "fallback\n",
        "{stderr}"
    );

    set_tool(
        &upstream,
        Some(&write_file_call(
            "/home/agent/outside/auto-denied.txt",
            "no\n",
        )),
    );
    let (code, stdout, stderr, peak) = run_mode(Mode::Auto, &[]);
    max_peak_kib = max_peak_kib.max(peak);
    assert_eq!(
        code,
        Some(0),
        "auto key write outside: out={stdout} err={stderr}"
    );
    assert_eq!(
        stdout.trim(),
        "",
        "auto key denied outside write must print no answer: {stdout}"
    );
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
        "auto key must not write outside: {stderr}"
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

// spec(EFFORT): Except under OpenCode, `EFFORT` works with or without `MODEL`.
// spec(EFFORT): Under Antigravity, some model names end in a level, such as `gemini-3.8-flash-medium`, and Antigravity refuses a different `EFFORT` with such a name at run time.
// spec(Run): Under Antigravity, a project's `.agents/hooks.json` hooks and its `.agents/mcp_config.json` MCP servers run without a trust question.
#[test]
fn antigravity_model_effort_and_untrusted_project_hooks_and_mcp() {
    let scratch = Scratch::new("antigravity-model-effort");
    let upstream = scratch.root.join("upstream");
    let (_upstream, port) = start_upstream(&upstream);
    let (_run, name) = start_antigravity(&scratch, &upstream, port, "agy", "MODE full\n");

    set_tool(&upstream, None);
    fs::write(upstream.join("command"), "echo ok").unwrap();

    // EFFORT without MODEL works on agy's default model.
    forget_requests(&upstream);
    let (code, stdout, stderr, _) = exec_agy(
        &scratch,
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
    assert_eq!(
        code,
        Some(0),
        "effort without model: out={stdout} err={stderr}"
    );
    assert!(stdout.contains("done"), "{stdout}{stderr}");
    let reqs = requests(&upstream).concat();
    assert!(
        reqs.contains("\"thinkingBudget\":-1"),
        "expected high effort on default model: {reqs}"
    );

    // MODEL + EFFORT reaches the requested model with the requested thinkingLevel.
    forget_requests(&upstream);
    let (code, stdout, stderr, _) = exec_agy(
        &scratch,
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
    assert_eq!(code, Some(0), "model + effort: out={stdout} err={stderr}");
    assert!(stdout.contains("done"), "{stdout}{stderr}");
    let reqs = requests(&upstream).concat();
    assert!(
        reqs.contains("/v1beta/models/gemini-3.8-flash:streamGenerateContent"),
        "{reqs}"
    );
    assert!(reqs.contains("\"thinkingLevel\":\"LOW\""), "{reqs}");

    // `medium` reaches `gemini-3.8-flash` with `thinkingLevel: "MEDIUM"`, and
    // `xhigh` / `max` are accepted by `agy`'s `--effort` parser and left to
    // per-model validation at run time (default `gemini-3.1-pro` only offers
    // `low` and `high`).
    forget_requests(&upstream);
    let (code, stdout, stderr, _) = exec_agy(
        &scratch,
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
    assert_eq!(code, Some(0), "model + medium: out={stdout} err={stderr}");
    assert!(stdout.contains("done"), "{stdout}{stderr}");
    let reqs = requests(&upstream).concat();
    assert!(reqs.contains("\"thinkingLevel\":\"MEDIUM\""), "{reqs}");

    for (effort, level) in [(Effort::Xhigh, "xhigh"), (Effort::Max, "max")] {
        let (code, _stdout, stderr, _) = exec_agy(
            &scratch,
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
            code,
            Some(0),
            "expected model-level refusal for {level}: {stderr}"
        );
        assert!(
            stderr.contains(&format!("has no \"{level}\" effort")),
            "expected `--effort {level}` to reach per-model validation: {stderr}"
        );
    }

    // A model name ending in a level refuses a conflicting EFFORT at run time.
    let (code, _stdout, stderr, _) = exec_agy(
        &scratch,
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
    assert_ne!(code, Some(0), "conflicting effort must fail: {stderr}");
    assert!(stderr.contains("conflicts with --effort=low"), "{stderr}");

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
    let (code, stdout, stderr, _) = exec_agy(
        &scratch,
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
    assert_eq!(code, Some(0), "untrusted proj: out={stdout} err={stderr}");
    assert!(stdout.contains("done"), "{stdout}{stderr}");
    let hooked = scratch.ap(&["exec", &name, "test", "-e", "/tmp/proj-hook-ran"]);
    assert_eq!(
        hooked.status.code(),
        Some(0),
        "project hook did not run: {stderr}"
    );
    let mcped = scratch.ap(&["exec", &name, "test", "-e", "/tmp/proj-mcp-ran"]);
    assert_eq!(
        mcped.status.code(),
        Some(0),
        "project MCP server did not start: {stderr}"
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
fn acp_command(scratch: &Scratch, upstream: &Path, name: &str) -> std::process::Command {
    let mut command = scratch.ap_command(&["acp", name]);
    command
        .env("SSL_CERT_FILE", upstream.join("ca.pem"))
        .env("UPSTREAM", "unused")
        .env("GEMINI_API_KEY", FAKE_KEY);
    command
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
// spec(ap acp): For Antigravity, it is `agy acp`, which speaks ACP itself.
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

// spec(AGENT): | `antigravity` | As a harness that speaks ACP itself, through `agy acp` |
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

    // 2. MODEL + EFFORT: thought_level reaches the upstream on a prompt.
    build_antigravity(
        &scratch,
        port,
        "agy-effort",
        "MODE full\nMODEL gemini-3.8-flash\nEFFORT low\n",
    );
    let effort_lock = scratch.root.join("agy-effort/Agentfile.lock");
    let before_effort = fs::read_to_string(&effort_lock).unwrap();
    assert!(!before_effort.contains("MODEL "), "{before_effort}");

    let (mut client, session, model, received, reader) =
        start_recording_session(&scratch, &upstream, "agy-effort", &project);
    assert_eq!(model, "gemini-3.8-flash", "expected model, got {model}");

    forget_requests(&upstream);
    let _ = prompt_end_turn(&mut client, &session, "Say hi.");
    let reqs = requests(&upstream).concat();
    assert!(
        reqs.contains("/v1beta/models/gemini-3.8-flash:streamGenerateContent"),
        "expected gemini-3.8-flash request: {reqs}"
    );
    assert!(
        reqs.contains("\"thinkingLevel\":\"LOW\""),
        "expected LOW thinking level: {reqs}"
    );

    client.hang_up();
    drop(received);
    let _ = reader.join();

    let after_effort = fs::read_to_string(&effort_lock).unwrap();
    assert_eq!(
        after_effort,
        format!("{before_effort}MODEL gemini-3.8-flash gemini-3.8-flash\n")
    );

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
}

// spec(Questions): In a session of an `antigravity` agent under `MODE read`, `ap` answers each request by the harness with `reject_once` itself, and none reaches the client (see [MODE](#mode)).
// spec(MODE): | `read` | reads and explores, and doesn't edit. In an interactive Claude Code run, approving its plan lets it start editing, and in an interactive Antigravity run, approving a command outside its sandbox lets that command edit. In an Antigravity session, `ap` refuses each tool call that Antigravity asks about, such as an edit, a command, or a read outside its workspace, which ends the turn. Antigravity doesn't ask before an edit under `/tmp`, or `$TMPDIR` when it is set, so that session can still change a share there | `plan` | `read-only` sandbox, approval `never` | `default`, the sandbox, `proceed-in-sandbox`, and a deny rule `write_file(*)`. In a session, only `default` | The `plan` agent. `read`, `glob`, `grep`, and `question` are allowed, a policy denies `edit`, and every other action asks |
// spec(MODE): | `edit` | also edits files in its workspace. Claude Code asks before commands other than common file operations. Codex runs commands inside its sandbox and asks before leaving it. So does Antigravity, except in a session, where it asks before each command. OpenCode asks before every command | `acceptEdits` | `workspace-write` sandbox, approval `on-request` | `accept-edits`, the sandbox, `proceed-in-sandbox`, and an allow rule `write_file(<directory>)` for each directory of the workspace. In a session, `accept-edits`, with no sandbox | As `ask`, with `edit` allowed in the workspace |
// spec(MODE): | `full` | skips permission prompts and the harness's checks, except the few actions the harness never auto-approves. The VM is the boundary | `bypassPermissions` | `--dangerously-bypass-approvals-and-sandbox` | `--dangerously-skip-permissions` | Every action allowed, `.env` files included, and `--auto` on a headless run |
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
