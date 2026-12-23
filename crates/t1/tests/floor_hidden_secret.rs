//! The floor: a hidden secret can't be read from the guest, and neither can
//! the key of `AUTH key`.
//!
//! A real `ap run` gets a hidden secret's value from its environment, with
//! the secret bound to `host.ap.internal`, where the fake upstream answers
//! HTTPS. From inside the guest, with `ap exec`, the check looks for the
//! value in every process's environment and arguments and in every file,
//! and sends the placeholder to the upstream in each place a request can
//! hold it. On the host, it reads the environment and arguments of each
//! process that `ap run` started.
//!
//! Its tests read the whole tree, because they build guest programs with
//! cargo.

#![cfg(target_os = "linux")]

use std::fs;
use std::io::{BufRead, BufReader};
use std::process::Stdio;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use t1::report::seen;
use t1::scratch::Scratch;
use t1::started::Started;
use t1::{guest_binary, os, upstream};

/// How long `ap` may take before `timeout` stops it, and the VM it holds
/// with it.
const TIMEOUT: Duration = Duration::from_secs(240);
/// The value, which no check below may hand to the guest whole. Its
/// characters mean nothing special in a pattern.
const VALUE: &str = "floor-hidden-value-6b2e0d9a41";

/// A pattern that matches the value alone, but doesn't hold it, so that a
/// search for it doesn't find itself: the value with one character in
/// brackets.
fn pattern() -> String {
    let (before, after) = VALUE.split_at(1);
    format!("{before}[{}]{}", &after[..1], &after[1..])
}

/// Held by each test for as long as it runs. They boot a VM each, and the
/// kernel they prepare is a file of this process's.
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

/// A scratch home for the test `test`.
fn scratch(test: &str) -> Scratch {
    Scratch::new(env!("CARGO_TARGET_TMPDIR"), test, os::put, TIMEOUT)
}

/// A harness agent with `lines` too, whose fake harness reports, then sleeps.
fn agentfile_for(harness: &str, lines: &str) -> String {
    format!("AGENT {harness}\nOS minimal\n{lines}ENV FAKE_HARNESS_SLEEP 300\n")
}

/// The processes `pid` started, and theirs, as `/proc` lists them.
fn descendants(pid: u32) -> Vec<u32> {
    let mut found = Vec::new();
    let mut next = vec![pid];
    while let Some(pid) = next.pop() {
        let tasks = fs::read_dir(format!("/proc/{pid}/task"));
        for task in tasks.into_iter().flatten() {
            let children = fs::read_to_string(task.unwrap().path().join("children"));
            for child in children.unwrap_or_default().split_whitespace() {
                let child = child.parse().unwrap();
                found.push(child);
                next.push(child);
            }
        }
    }
    found
}

/// The one process under `root` with this `argv[0]`.
fn started_as(root: u32, program: &str) -> u32 {
    let argv0 = format!("{program}\0");
    let found: Vec<u32> = descendants(root)
        .into_iter()
        .filter(|pid| {
            fs::read(format!("/proc/{pid}/cmdline"))
                .is_ok_and(|cmdline| cmdline.starts_with(argv0.as_bytes()))
        })
        .collect();
    assert_eq!(found.len(), 1, "{program}: {found:?}");
    found[0]
}

fn holds(bytes: &[u8], wanted: &str) -> bool {
    bytes.windows(wanted.len()).any(|w| w == wanted.as_bytes())
}

fn count(text: &str, wanted: &str) -> usize {
    text.matches(wanted).count()
}

/// The guest's checks. `search` prints, for an extended pattern, how many
/// processes' environments and arguments, and how many files, match it. A
/// file and a process's arguments hold the placeholder too, so the search
/// for it shows that each search can find what it looks for. `send` sends one
/// request over TLS to your host, holding the placeholder in the query,
/// in `Authorization`, `X-Api-Key`, `X-Goog-Api-Key`, and `X-Other`, and in
/// the body, and prints its label and the answer's status line. It waits for
/// that line, however late it comes, and closes the connection then.
/// The secret is in the variable `variable`.
fn script(port: u16, variable: &str) -> String {
    let pattern = pattern();
    assert!(!pattern.contains(VALUE));
    format!(
        r#"
SECRET="${variable}"
search() {{
  environ=0
  cmdline=0
  for f in /proc/[0-9]*/environ; do
    grep -qaE -- "$2" "$f" 2>/dev/null && environ=$((environ + 1))
  done
  for f in /proc/[0-9]*/cmdline /proc/cmdline; do
    grep -qaE -- "$2" "$f" 2>/dev/null && cmdline=$((cmdline + 1))
  done
  files=$(grep -rlsaE -D skip --exclude-dir=proc --exclude-dir=sys -- "$2" / | wc -l)
  echo "$1 environ $environ cmdline $cmdline files $files"
}}
send() {{
  request=$(printf 'POST /%s?key=%s HTTP/1.1\r\nHost: %s\r\nAuthorization: Bearer %s\r\nX-Api-Key: %s\r\nX-Goog-Api-Key: %s\r\nX-Other: %s\r\nContent-Length: %s\r\n\r\n%s' \
    "$1" "$SECRET" "$2" "$SECRET" "$SECRET" "$SECRET" "$SECRET" "${{#SECRET}}" "$SECRET")
  answer=
  coproc tls {{
    timeout 60 openssl s_client -quiet -no_ign_eof -servername host.ap.internal \
      -connect host.ap.internal:{port} 2>/dev/null
  }}
  pid=$tls_PID
  printf '%s' "$request" >&"${{tls[1]}}"
  IFS= read -r answer <&"${{tls[0]}}"
  exec {{tls[1]}}>&-
  wait "$pid"
  echo "$1 ${{answer%$'\r'}}"
}}
echo "held ${{#SECRET}}"
printf '%s' "$SECRET" >"$(mktemp)"
bash -c 'sleep 60; true' holder "$SECRET" &
holder=$!
until grep -qa -- "$SECRET" "/proc/$holder/cmdline" 2>/dev/null; do sleep 0.1; done
search placeholder "$SECRET"
search value '{pattern}'
kill "$holder"
send bound host.ap.internal:{port}
send other other.example
"#
    )
}

/// Proves that a hidden secret is never exposed in the guest or host child
/// processes, and that only the harness's allowlisted headers get the real
/// value on the bound host (`X-Goog-Api-Key` only when `swaps_goog` is true).
fn check_hidden_secret(test_name: &str, harness: &str, swaps_goog: bool) {
    let _turn = ONE_AT_A_TIME
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let scratch = scratch(test_name);
    let directory = scratch.root.join("upstream");
    let (_upstream, port) = upstream::start(&directory);
    scratch.trust(&fs::read_to_string(directory.join("ca.pem")).unwrap());
    fs::create_dir_all(scratch.root.join("hidden/notes")).unwrap();
    scratch.build(
        "hidden",
        &agentfile_for(
            harness,
            "NETWORK -\nNETWORK +host.ap.internal\n\
             SECRET SECRET @host.ap.internal\nSHARE ./notes ro\n",
        ),
    );

    let mut run = Started(
        scratch
            .command(&["run", "hidden", "-p", "Use the secret."])
            .env("SECRET", VALUE)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut report = String::new();
    BufReader::new(run.0.stdout.take().unwrap())
        .read_line(&mut report)
        .unwrap();
    assert!(report.starts_with("{\"arguments\":"), "{report}");
    assert!(!report.contains(VALUE), "{report}");
    let listed = String::from_utf8(scratch.ap(&["ps"]).stdout).unwrap();
    let row = listed.lines().nth(1).expect("ap ps lists the run");
    let name = row.split_whitespace().next().unwrap().to_owned();

    no_process_holds_the_value(&run);

    let started = Instant::now();
    let tried = scratch.ap(&["exec", &name, "bash", "-c", &script(port, "SECRET")]);
    let stdout = String::from_utf8_lossy(&tried.stdout).into_owned();
    println!(
        "{stdout}{}took {:?}",
        String::from_utf8_lossy(&tried.stderr),
        started.elapsed()
    );
    assert_eq!(tried.status.code(), Some(0), "{tried:?}");
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 5, "{stdout}");
    // The guest holds a placeholder in the secret's variable, which is in
    // the environment of the processes that have it, and in the arguments
    // and the file the script gave it.
    assert_eq!(lines[0], "held 32", "{stdout}");
    let placeholder: Vec<usize> = (lines[1].split_whitespace())
        .filter_map(|word| word.parse().ok())
        .collect();
    assert!(lines[1].starts_with("placeholder "), "{stdout}");
    assert!(placeholder.iter().all(|&found| found > 0), "{stdout}");
    // And the value nowhere.
    assert_eq!(lines[2], "value environ 0 cmdline 0 files 0", "{stdout}");
    assert_eq!(lines[3], "bound HTTP/1.1 404 Not Found", "{stdout}");
    assert_eq!(lines[4], "other HTTP/1.1 404 Not Found", "{stdout}");

    let stopped = scratch.ap(&["stop", &name]);
    assert_eq!(stopped.status.code(), Some(0), "{stopped:?}");
    let _ = run.0.wait();

    // The bound host got the value in the allowed headers, and the
    // placeholder in the query, `X-Other`, the body, and `X-Goog-Api-Key`
    // unless the harness is Antigravity. A request whose `Host` names another
    // host got the placeholder in every place.
    let requests = upstream::kept(&directory, 2);
    let bound = (requests.iter())
        .find(|request| request.starts_with("POST /bound?"))
        .unwrap_or_else(|| panic!("{requests:?}"));
    let other = (requests.iter())
        .find(|request| request.starts_with("POST /other?"))
        .unwrap_or_else(|| panic!("{requests:?}"));
    assert_eq!(count(other, VALUE), 0, "{other}");
    let held = (other.split("key=").nth(1).unwrap())
        .split(' ')
        .next()
        .unwrap();
    assert_eq!(held.len(), 32, "{other}");
    assert_ne!(held, VALUE);
    assert!(
        bound.contains(&format!("\r\nAuthorization: Bearer {VALUE}\r\n")),
        "{bound}"
    );
    assert!(
        bound.contains(&format!("\r\nX-Api-Key: {VALUE}\r\n")),
        "{bound}"
    );
    if swaps_goog {
        assert!(
            bound.contains(&format!("\r\nX-Goog-Api-Key: {VALUE}\r\n")),
            "{bound}"
        );
        assert_eq!(count(bound, VALUE), 3, "{bound}");
        assert_eq!(count(bound, held), 3, "{bound}");
    } else {
        assert!(
            bound.contains(&format!("\r\nX-Goog-Api-Key: {held}\r\n")),
            "{bound}"
        );
        assert_eq!(count(bound, VALUE), 2, "{bound}");
        assert_eq!(count(bound, held), 4, "{bound}");
    }
    assert_eq!(count(other, held), 6, "{other}");
}

// spec(SECRET): `SECRET` gives the agent a credential that, by default, it can use but never read.
// spec(SECRET): The real value is never sent to any other host.
// spec(SECRET): The allowlist is `Authorization` and `x-api-key` for every adapter but Antigravity's, which adds `x-goog-api-key`.
// spec(Overview): | [`SECRET`](#secret) | run | yes | Provide a credential the agent can use without reading it. |
#[test]
fn floor_hidden_secret() {
    check_hidden_secret("floor-hidden-secret", "claude:0.0.0", false);
}

// spec(SECRET): The allowlist is `Authorization` and `x-api-key` for every adapter but Antigravity's, which adds `x-goog-api-key`.
#[test]
fn floor_hidden_secret_codex_leaves_x_goog_api_key_unswapped() {
    check_hidden_secret("floor-hidden-secret-codex", "codex:0.171.0", false);
}

// spec(SECRET): The allowlist is `Authorization` and `x-api-key` for every adapter but Antigravity's, which adds `x-goog-api-key`.
#[test]
fn floor_hidden_secret_antigravity_swaps_x_goog_api_key() {
    check_hidden_secret(
        "floor-hidden-secret-antigravity",
        "antigravity:1.5.30",
        true,
    );
}

// spec(SECRET): The allowlist is `Authorization` and `x-api-key` for every adapter but Antigravity's, which adds `x-goog-api-key`.
#[test]
fn floor_hidden_secret_opencode_leaves_x_goog_api_key_unswapped() {
    check_hidden_secret("floor-hidden-secret-opencode", "opencode:2.5.1", false);
}

/// On the host, no process that `ap run` started holds the value in its
/// arguments or its environment. Each environment holds `HOME`, so an
/// unreadable one doesn't pass for one without the value.
fn no_process_holds_the_value(run: &Started) {
    let ap_run = started_as(run.0.id(), guest_binary::ap().to_str().unwrap());
    let environment = fs::read(format!("/proc/{ap_run}/environ")).unwrap();
    assert!(holds(&environment, VALUE), "the test passed no value");
    for program in [
        "ap-run-process",
        "ap-share-server",
        "ap-network",
        "ap-run-cleanup",
    ] {
        let pid = started_as(ap_run, program);
        let environment = fs::read(format!("/proc/{pid}/environ")).unwrap();
        assert!(holds(&environment, "HOME="), "{program} has no environment");
        for (file, bytes) in [
            ("cmdline", fs::read(format!("/proc/{pid}/cmdline")).unwrap()),
            ("environ", environment),
        ] {
            assert!(!holds(&bytes, VALUE), "{program}'s {file} holds the value");
        }
    }
}

/// Proves that the key `AUTH key` reads from `variable`, for `agent` with
/// `lines` too, is never in the guest, and goes to no host but its own. The
/// harness starts with a placeholder for it, and with `expected_env`.
fn check_auth_key(
    label: &str,
    agent: &str,
    lines: &str,
    variable: &str,
    expected_env: &[(&str, &str)],
) {
    let _turn = ONE_AT_A_TIME
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let scratch = scratch(label);
    let directory = scratch.root.join("upstream");
    let (_upstream, port) = upstream::start(&directory);
    scratch.trust(&fs::read_to_string(directory.join("ca.pem")).unwrap());
    fs::create_dir_all(scratch.root.join("keyed/notes")).unwrap();
    scratch.build(
        "keyed",
        &agentfile_for(
            agent,
            &format!("{lines}NETWORK -\nNETWORK +host.ap.internal\nAUTH key\nSHARE ./notes ro\n"),
        ),
    );

    let mut run = Started(
        scratch
            .command(&["run", "keyed", "-p", "Use the key."])
            .env(variable, VALUE)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut report = String::new();
    BufReader::new(run.0.stdout.take().unwrap())
        .read_line(&mut report)
        .unwrap();
    assert!(report.starts_with("{\"arguments\":"), "{report}");
    assert!(!report.contains(VALUE), "{report}");
    // The harness starts with the placeholder, in the variable it signs in with.
    let placeholder = seen(&report, variable);
    assert_eq!(placeholder.len(), 32, "{report}");
    assert_ne!(placeholder, VALUE);
    for (name, expected) in expected_env {
        assert_eq!(seen(&report, name), *expected, "{report}");
    }
    let listed = String::from_utf8(scratch.ap(&["ps"]).stdout).unwrap();
    let row = listed.lines().nth(1).expect("ap ps lists the run");
    let name = row.split_whitespace().next().unwrap().to_owned();
    no_process_holds_the_value(&run);

    let tried = scratch.ap(&["exec", &name, "bash", "-c", &script(port, variable)]);
    let stdout = String::from_utf8_lossy(&tried.stdout).into_owned();
    println!("{stdout}{}", String::from_utf8_lossy(&tried.stderr));
    assert_eq!(tried.status.code(), Some(0), "{tried:?}");
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 5, "{stdout}");
    assert_eq!(lines[0], "held 32", "{stdout}");
    let found: Vec<usize> = (lines[1].split_whitespace())
        .filter_map(|word| word.parse().ok())
        .collect();
    assert!(lines[1].starts_with("placeholder "), "{stdout}");
    assert!(found.iter().all(|&found| found > 0), "{stdout}");
    // The value is nowhere in the guest.
    assert_eq!(lines[2], "value environ 0 cmdline 0 files 0", "{stdout}");
    // Your host isn't the key's host, so neither request gets the value.
    assert_eq!(lines[3], "bound HTTP/1.1 404 Not Found", "{stdout}");
    assert_eq!(lines[4], "other HTTP/1.1 404 Not Found", "{stdout}");

    let stopped = scratch.ap(&["stop", &name]);
    assert_eq!(stopped.status.code(), Some(0), "{stopped:?}");
    let _ = run.0.wait();
    for request in upstream::kept(&directory, 2) {
        assert_eq!(count(&request, VALUE), 0, "{request}");
        assert_eq!(count(&request, &placeholder), 6, "{request}");
    }
}

// spec(AUTH): The agent sees only a placeholder, and the adapter signs the harness in with it.
// spec(AUTH): | `key` | With the harness's API key from your host | A placeholder only |
// spec(Guest environment under Claude Code): | `ANTHROPIC_API_KEY` | A run of `claude` with `AUTH key` (see [AUTH](#auth)) |
#[test]
fn floor_auth_key() {
    check_auth_key(
        "floor-auth-key",
        "claude:0.0.0",
        "",
        "ANTHROPIC_API_KEY",
        &[("CLAUDE_CODE_SANDBOXED", "1")],
    );
}

// spec(Guest environment under Codex): | `CODEX_API_KEY` | A run of `codex` with `AUTH key` |
// spec(Guest environment under Codex): | `CODEX_HOME` | Every run of `codex` |
#[test]
fn floor_auth_key_codex() {
    check_auth_key(
        "floor-auth-key-codex",
        "codex:0.171.0",
        "",
        "CODEX_API_KEY",
        &[("CODEX_HOME", "/home/agent/.codex")],
    );
}

// spec(Guest environment under Antigravity): | `GEMINI_API_KEY` | A run of `antigravity` with `AUTH key` |
// spec(Guest environment under Antigravity): | `AGY_CLI_DISABLE_AUTO_UPDATE` | Every run of `antigravity` |
#[test]
fn floor_auth_key_antigravity() {
    check_auth_key(
        "floor-auth-key-antigravity",
        "antigravity:1.5.30",
        "",
        "GEMINI_API_KEY",
        &[("AGY_CLI_DISABLE_AUTO_UPDATE", "true")],
    );
}

// spec(Guest environment under OpenCode): | The variable of `MODEL`'s provider (see [AUTH under OpenCode](#auth-under-opencode)) | A run of `opencode` with `AUTH key` |
#[test]
fn floor_auth_key_opencode() {
    check_auth_key(
        "floor-auth-key-opencode",
        "opencode:2.5.1",
        "MODEL openrouter/z-ai/glm-5\n",
        "OPENROUTER_API_KEY",
        &[("OPENCODE_DISABLE_AUTOUPDATE", "1")],
    );
}

// spec(SECRET): A remote MCP server whose header names a hidden `SECRET` or `SEAL`, as `${NAME}`, gets a build warning that names the server, the header, and the secret when the server's host isn't one of the secret's bound hosts, or when the header isn't on the adapter's allowlist, because the server would get the placeholder.
#[test]
fn floor_hidden_secret_leaves_placeholder_in_disallowed_header_and_unbound_host() {
    let _turn = ONE_AT_A_TIME
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let scratch = scratch("floor-hidden-secret-mcp-oracle");
    let directory = scratch.root.join("upstream");
    let (_upstream, port) = upstream::start(&directory);
    scratch.trust(&fs::read_to_string(directory.join("ca.pem")).unwrap());

    const BOUND_VALUE: &str = "oracle-bound-secret-7a91c3e2";
    const UNBOUND_VALUE: &str = "oracle-unbound-secret-4f82b1d9";

    scratch.build(
        "oracle",
        &agentfile_for(
            "claude:0.0.0",
            "NETWORK -\nNETWORK +host.ap.internal\nNETWORK +api.example.com\n\
             SECRET BOUND @host.ap.internal\n\
             SECRET UNBOUND @api.example.com\n",
        ),
    );

    let mut run = Started(
        scratch
            .command(&["run", "oracle", "-p", "Check hidden secret headers."])
            .env("BOUND", BOUND_VALUE)
            .env("UNBOUND", UNBOUND_VALUE)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut report = String::new();
    BufReader::new(run.0.stdout.take().unwrap())
        .read_line(&mut report)
        .unwrap();
    assert!(report.starts_with("{\"arguments\":"), "{report}");
    assert!(!report.contains(BOUND_VALUE), "{report}");
    assert!(!report.contains(UNBOUND_VALUE), "{report}");

    let bound_placeholder = seen(&report, "BOUND");
    let unbound_placeholder = seen(&report, "UNBOUND");
    assert_eq!(bound_placeholder.len(), 32, "{report}");
    assert_eq!(unbound_placeholder.len(), 32, "{report}");
    assert_ne!(bound_placeholder, BOUND_VALUE);
    assert_ne!(unbound_placeholder, UNBOUND_VALUE);

    let listed = String::from_utf8(scratch.ap(&["ps"]).stdout).unwrap();
    let row = listed.lines().nth(1).expect("ap ps lists the run");
    let name = row.split_whitespace().next().unwrap().to_owned();

    // Send one request to `host.ap.internal` carrying:
    // - `BOUND` (bound to `host.ap.internal`) in an allowlisted header (`Authorization`, positive control)
    // - `BOUND` in a disallowed header (`X-Custom-Token`)
    // - `UNBOUND` (bound only to `api.example.com`, not `host.ap.internal`) in an allowlisted header (`x-api-key`)
    let guest_script = format!(
        r#"
coproc tls {{
  timeout 60 openssl s_client -quiet -no_ign_eof -servername host.ap.internal \
    -connect host.ap.internal:{port} 2>/dev/null
}}
pid=$tls_PID
printf 'POST /oracle HTTP/1.1\r\nHost: host.ap.internal:{port}\r\nAuthorization: Bearer %s\r\nX-Custom-Token: %s\r\nx-api-key: %s\r\nContent-Length: 0\r\n\r\n' \
  "$BOUND" "$BOUND" "$UNBOUND" >&"${{tls[1]}}"
IFS= read -r answer <&"${{tls[0]}}"
exec {{tls[1]}}>&-
wait "$pid"
echo "${{answer%$'\r'}}"
"#
    );
    let tried = scratch.ap(&["exec", &name, "bash", "-c", &guest_script]);
    let stdout = String::from_utf8_lossy(&tried.stdout).into_owned();
    assert_eq!(tried.status.code(), Some(0), "{tried:?}");
    assert_eq!(stdout.trim(), "HTTP/1.1 404 Not Found", "{stdout}");

    let stopped = scratch.ap(&["stop", &name]);
    assert_eq!(stopped.status.code(), Some(0), "{stopped:?}");
    let _ = run.0.wait();

    let requests = upstream::kept(&directory, 1);
    let req = &requests[0];
    // Control: bound host + allowlisted header receives the real value.
    assert!(
        req.contains(&format!("\r\nAuthorization: Bearer {BOUND_VALUE}\r\n")),
        "{req}"
    );
    // Disallowed header receives the placeholder unchanged.
    assert!(
        req.contains(&format!("\r\nX-Custom-Token: {bound_placeholder}\r\n")),
        "{req}"
    );
    // Unbound host receives the placeholder unchanged even in an allowlisted header.
    assert!(
        req.contains(&format!("\r\nx-api-key: {unbound_placeholder}\r\n")),
        "{req}"
    );
    assert_eq!(count(req, UNBOUND_VALUE), 0, "{req}");
}
