//! Real Antigravity (`agy`) in a guest, with no credentials: a static `ap`
//! builds an agent from Google's release, and `agy` runs headless turns
//! against the fake Gemini model in `fake-upstream`, and shows its settings
//! offline through `/config` with a dummy key.

#![cfg(target_os = "linux")]

use std::fs;
use std::path::Path;
use std::time::Duration;

use agentfile::{Auth, Effort, Mode};
use extensions::json;

mod common;
use common::{
    Interactive, MCP_SERVER, Scratch, UPSTREAM_LINES, listed, pin, requests, start_upstream,
};

/// A key in the shape of Google's Gemini API key, which isn't a real one.
const FAKE_KEY: &str = "AIzaSyNotARealKeyForT2Tests000000000000";

/// How long Antigravity may take to start or answer in a guest.
const WITHIN: Duration = Duration::from_secs(600);

/// Strips ANSI escape sequences from `screen`, replacing control sequences
/// with spaces so table columns stay readable.
fn plain_text(screen: &str) -> String {
    let mut text = String::new();
    let mut chars = screen.chars();
    while let Some(c) = chars.next() {
        match c {
            '\x1b' => match chars.next() {
                Some(' '..='/') => {
                    for next in chars.by_ref() {
                        if !(' '..='/').contains(&next) {
                            break;
                        }
                    }
                }
                Some('[') => {
                    text.push(' ');
                    for next in chars.by_ref() {
                        if ('\x40'..='\x7e').contains(&next) {
                            break;
                        }
                    }
                }
                Some(']' | 'P' | '_' | '^') => {
                    while let Some(next) = chars.next() {
                        if next == '\x07' {
                            break;
                        }
                        if next == '\x1b' {
                            chars.next();
                            break;
                        }
                    }
                }
                _ => {}
            },
            c if c.is_control() && c != '\n' => text.push(' '),
            c => text.push(c),
        }
    }
    text
}

/// Removes the requests that the fake upstream in `upstream` kept.
fn forget_requests(upstream: &Path) {
    for request in fs::read_dir(upstream.join("requests")).unwrap() {
        fs::remove_file(request.unwrap().path()).unwrap();
    }
}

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
/// upstream on `port`, starts it interactively in a terminal, and returns the
/// run and its name once `ap ps` lists it.
fn start_antigravity(
    scratch: &Scratch,
    upstream: &Path,
    port: u16,
    name: &str,
    extra: &str,
) -> (Interactive, String) {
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
        let run_name = listed(&scratch, &mut run);
        if name == "agy-read" {
            let diag = scratch.ap(&[
                "exec",
                &run_name,
                "sh",
                "-c",
                "echo 'MAX_USER_NS=' $(cat /proc/sys/user/max_user_namespaces 2>&1 || true); \
                 echo 'UNPRIV_CLONE=' $(cat /proc/sys/kernel/unprivileged_userns_clone 2>&1 || true); \
                 echo 'DEV=' $(ls /dev 2>&1 || true); \
                 echo 'UTS=' $(unshare --user --uts echo ok 2>&1 || true); \
                 echo 'MNT=' $(unshare --user --mount echo ok 2>&1 || true); \
                 echo 'PID=' $(unshare --user --pid --fork echo ok 2>&1 || true); \
                 echo 'NET=' $(unshare --user --net echo ok 2>&1 || true); \
                 /usr/local/bin/agy --sandbox --log-file /tmp/agy-d.log --model bogus -p hi >/dev/null 2>&1 || true; \
                 grep -iE 'sandbox|exebox|namespace|shm|uts|available' /tmp/agy-d.log 2>&1 | head -n 40 || true",
            ]);
            eprintln!(
                "GUEST_DIAG:\n{}\n{}",
                String::from_utf8_lossy(&diag.stdout),
                String::from_utf8_lossy(&diag.stderr)
            );
        }
        run.wait_until(&format!("{name} prompt"), WITHIN, |shown| {
            plain_text(shown).contains("for shortcuts")
        });
        run.send(b"/config\r");
        run.wait_until(&format!("{name} /config"), WITHIN, |shown| {
            plain_text(shown).contains("Clear Search/Exit")
        });
        let text = plain_text(&run.shown());
        let has_line = |key: &str, value: &str| {
            text.lines()
                .any(|line| line.contains(key) && line.contains(value))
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
