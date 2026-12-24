//! Chromium in a real desktop run: a static `ap` builds an agent with no
//! `OS` line, on the OS layers that `guest/os/pin.toml` pins, and runs it,
//! with the fake harness. The fake upstream stands in for a server on your
//! host, behind a URL rule, and a hidden secret is bound to it. Nothing
//! reaches the internet. One run serves every check, because Chromium is
//! slow to start.
//!
//! Its tests read the whole tree, because they build guest programs with
//! cargo.

#![cfg(target_os = "linux")]

use std::fs;
use std::time::Duration;

use t1::report::seen;
use t1::scratch::{Run, Scratch};
use t1::{os, upstream};

/// How long one command may take before `timeout` stops it, and any VM it
/// holds with it. A guard against a hang, far past the seconds Chromium
/// takes to start.
const TIMEOUT: Duration = Duration::from_secs(240);
/// The value, which the guest never holds.
const VALUE: &str = "desktop-chromium-value-3f9c27e1b4";

/// What the guest runs, as `agent`, with `bash`. It asks the built-in MCP
/// server to launch Chromium, waits for DevTools on its port, and prints
/// what `/json/version` gives on one line. It prints the status that
/// Debian's `chromium --version` exits with, and what it writes on stderr,
/// on one line, and the command line of the browser that `launch` started,
/// the first process with no `--type`. Then it opens a tab of its own, so
/// it needn't wait for Chromium's first, and drives it through DevTools,
/// with Node.js's WebSocket: Chromium sends `Authorization`, with the
/// placeholder in the secret's variable, on each request, and loads `url`.
/// The script prints the page's status, or why it failed.
fn script(url: &str) -> String {
    format!(
        r#"
set -euo pipefail
curl -sS --max-time 60 http://127.0.0.1:999/mcp -H 'Content-Type: application/json' \
  -H 'Accept: application/json, text/event-stream' \
  -d '{{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{{"name":"launch","arguments":{{"command":["chromium","about:blank"]}}}}}}' >&2
for _ in $(seq 600); do
  version=$(curl -sf --max-time 5 http://127.0.0.1:9222/json/version | tr -d '\n') && break
  sleep 0.1
done
echo "version $version"
status=0
wrapper=$(chromium --version 2>&1 > /dev/null | tr '\n' ' ') || status=$?
echo "wrapper $status $wrapper"
for process in /proc/[0-9]*; do
  flags=$(2> /dev/null tr '\0' ' ' < "$process/cmdline") || continue
  case $flags in
    /usr/lib/chromium/chromium\ *--type=*) ;;
    /usr/lib/chromium/chromium\ *) echo "browser $flags"; break ;;
  esac
done
node --input-type=module -e '
const [url, secret] = process.argv.slice(1);
const opened = await fetch("http://127.0.0.1:9222/json/new?about:blank", {{ method: "PUT" }});
const page = await opened.json();
const socket = new WebSocket(page.webSocketDebuggerUrl);
const waiting = new Map();
let done;
const finished = new Promise((resolve) => (done = resolve));
socket.onmessage = (event) => {{
  const message = JSON.parse(event.data);
  if (waiting.has(message.id)) waiting.get(message.id)(message);
  const params = message.params;
  if (params?.type !== "Document") return;
  if (message.method === "Network.responseReceived")
    done(`status ${{params.response.status}} ${{params.response.url}}`);
  if (message.method === "Network.loadingFailed") done(`failed ${{params.errorText}}`);
}};
await new Promise((resolve) => (socket.onopen = resolve));
let id = 0;
const send = (method, params = {{}}) =>
  new Promise((resolve) => {{
    waiting.set(++id, resolve);
    socket.send(JSON.stringify({{ id, method, params }}));
  }});
await send("Network.enable");
await send("Network.setExtraHTTPHeaders", {{ headers: {{ Authorization: "Bearer " + secret }} }});
await send("Page.navigate", {{ url }});
console.log(await finished);
process.exit(0);
' '{url}' "$SECRET"
"#
    )
}

// spec(SECRET): `ap` installs it in the guest's system store and Chromium's policy, and sets `NODE_EXTRA_CA_CERTS`, `SSL_CERT_FILE`, `REQUESTS_CA_BUNDLE`, `CURL_CA_BUNDLE`, and `GIT_SSL_CAINFO`, because many tools ignore the system store.
// spec(OS): Chromium that `launch` starts listens for DevTools on `127.0.0.1:9222` in the guest, where MCP browser tools in the guest can use it.
// spec(OS): In the `desktop` tier, `WAYLAND_DISPLAY` and `XDG_RUNTIME_DIR` name the display's socket, for the harness and for each command that `ap exec` runs.
// spec(OS): XWayland starts with the compositor, at display `:0`, which `DISPLAY` names for the harness and for each command that `ap exec` runs.
// spec(Guest environment): Every run has `HOME`, `USER`, `LOGNAME`, `PATH`, `BROWSER`, and the certificate variables that [SECRET](#secret) names, and a run in the `desktop` tier also has `WAYLAND_DISPLAY`, `XDG_RUNTIME_DIR`, and `DISPLAY`.
#[test]
fn chromium_trusts_the_run_s_authority_and_serves_devtools() {
    let scratch = Scratch::new(
        env!("CARGO_TARGET_TMPDIR"),
        "desktop-chromium",
        os::put_desktop,
        TIMEOUT,
    );
    let directory = scratch.root.join("upstream");
    let (_upstream, port) = upstream::start(&directory);
    scratch.trust(&fs::read_to_string(directory.join("ca.pem")).unwrap());
    let rule = format!("+https://host.ap.internal:{port}/allowed");
    // An agent with no `OS` line, whose fake harness reports, then sleeps.
    scratch.build(
        "browser",
        &format!(
            "AGENT claude:0.0.0\nNETWORK -\nNETWORK {rule}\nSECRET SECRET @host.ap.internal\n\
             ENV FAKE_HARNESS_SLEEP 300\n"
        ),
    );

    let mut command = scratch.command(&["run", "browser", "-p", "Browse."]);
    let Run {
        process: mut run,
        report,
        name,
        ..
    } = Run::start(&scratch, command.env("SECRET", VALUE));

    for (var, expected) in [
        ("HOME", "/home/agent"),
        ("USER", "agent"),
        ("LOGNAME", "agent"),
        ("BROWSER", "/usr/local/bin/xdg-open"),
        ("NODE_EXTRA_CA_CERTS", "/etc/ssl/certs/ca-certificates.crt"),
        ("SSL_CERT_FILE", "/etc/ssl/certs/ca-certificates.crt"),
        ("REQUESTS_CA_BUNDLE", "/etc/ssl/certs/ca-certificates.crt"),
        ("CURL_CA_BUNDLE", "/etc/ssl/certs/ca-certificates.crt"),
        ("GIT_SSL_CAINFO", "/etc/ssl/certs/ca-certificates.crt"),
        ("WAYLAND_DISPLAY", "wayland-0"),
        ("XDG_RUNTIME_DIR", "/run/user/1000"),
        ("DISPLAY", ":0"),
    ] {
        assert_eq!(seen(&report, var), expected, "{var}: {report}");
    }
    assert!(
        seen(&report, "PATH").ends_with(":/usr/local/bin:/usr/bin:/bin"),
        "{report}"
    );

    let url = format!("https://host.ap.internal:{port}/allowed/page");
    let browsed = scratch.ap(&["exec", &name, "bash", "-c", &script(&url)]);
    let stdout = String::from_utf8_lossy(&browsed.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&browsed.stderr);
    println!("{stdout}{stderr}");
    let lines: Vec<&str> = stdout.lines().collect();
    // A program in the guest reads DevTools' version from its port.
    assert!(
        lines
            .first()
            .is_some_and(|line| line.starts_with("version {")
                && line
                    .contains("\"webSocketDebuggerUrl\": \"ws://127.0.0.1:9222/devtools/browser/")),
        "{stdout}{stderr}"
    );
    // Each file that Debian's `chromium` sources runs without an error.
    assert_eq!(lines.get(1), Some(&"wrapper 0 "), "{stdout}{stderr}");
    // The guest has no `/dev/shm`, so Chromium keeps its shared memory in
    // `/tmp`, which is in memory too.
    assert!(
        lines.get(2).is_some_and(|line| line.starts_with("browser ")
            && line
                .split(' ')
                .any(|flag| flag == "--disable-dev-shm-usage")),
        "{stdout}{stderr}"
    );
    // Chromium got the upstream's answer, a 404, so it trusted the
    // certificate that the proxy made with the run's authority.
    assert_eq!(
        lines.get(3),
        Some(&&*format!("status 404 {url}")),
        "{stdout}{stderr}"
    );
    assert_eq!(browsed.status.code(), Some(0), "{browsed:?}");

    let stopped = scratch.ap(&["stop", &name]);
    assert_eq!(stopped.status.code(), Some(0), "{stopped:?}");
    let _ = run.0.wait();

    // The page's request reached the upstream with the value in place of
    // the placeholder that the guest held.
    let requests = upstream::kept(&directory, 1);
    assert!(
        requests[0].starts_with("GET /allowed/page HTTP/1.1\r\n"),
        "{requests:?}"
    );
    assert!(
        requests[0].contains(&format!("\r\nAuthorization: Bearer {VALUE}\r\n")),
        "{requests:?}"
    );
}
