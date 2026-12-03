//! Chromium in a real desktop run: a static `ap` builds an agent with no
//! `OS` line, on the OS layers that `guest/os/pin.toml` pins, and runs it,
//! with the fake harness. The fake upstream stands in for a server on your
//! host, behind a URL rule, and a hidden secret is bound to it. Nothing
//! reaches the internet. One run serves every check, because Chromium is
//! slow to start.

#![cfg(target_os = "linux")]

use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{self, Command, Output, Stdio};

use ap::fetch;
use ap::store::Store;
use t1::started::Started;
use t1::{guest_binary, kernel, os, upstream};

/// How long one command may take, in seconds, before `timeout` stops it,
/// and any VM it holds with it. A guard against a hang, far past the
/// seconds Chromium takes to start.
const TIMEOUT: &str = "240";
/// The value, which the guest never holds.
const VALUE: &str = "desktop-chromium-value-3f9c27e1b4";

/// A home of its own, with the kernel and the desktop tier's OS layers in
/// its store and the fake harness in its download cache, so that `ap` reads
/// none of the owner's files and fetches nothing.
struct Scratch {
    root: PathBuf,
    home: PathBuf,
    /// `XDG_RUNTIME_DIR`, where `ap` keeps the sockets of active runs. It
    /// is a short link, because a socket's address holds about 104 bytes,
    /// fewer than a deep checkout's target directory needs.
    runtime: PathBuf,
}

impl Scratch {
    fn new() -> Scratch {
        let root = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("ap-desktop-chromium-{}", process::id()));
        let _ = fs::remove_dir_all(&root);
        let home = root.join("home");
        Store::new(home.join(".local/share/ap"))
            .put(
                fetch::kernel().sha256,
                File::open(kernel::vmlinux()).unwrap(),
            )
            .unwrap();
        os::put_desktop(&home.join(".local/share/ap"));
        fs::create_dir_all(root.join("runtime")).unwrap();
        let runtime = PathBuf::from(format!("/tmp/t1-desktop-chromium-{}", process::id()));
        let _ = fs::remove_file(&runtime);
        symlink(root.join("runtime"), &runtime).unwrap();
        Scratch {
            root,
            home,
            runtime,
        }
    }

    /// Builds the agent `name`, a Claude Code agent with no `OS` line and
    /// `lines` too, whose fake harness reports, then sleeps.
    fn build(&self, name: &str, lines: &str) {
        let fake = guest_binary::fake_harness();
        let sum = Command::new("sha256sum").arg(&fake).output().unwrap();
        let digest = String::from_utf8(sum.stdout).unwrap()[..64].to_owned();
        let cache = self.home.join(".cache/ap");
        fs::create_dir_all(&cache).unwrap();
        fs::copy(&fake, cache.join(&digest)).unwrap();
        let dir = self.root.join(name);
        fs::create_dir_all(&dir).unwrap();
        let agentfile = format!("AGENT claude:0.0.0\n{lines}ENV FAKE_HARNESS_SLEEP 300\n");
        fs::write(dir.join("Agentfile"), &agentfile).unwrap();
        fs::write(
            dir.join("Agentfile.lock"),
            format!("HARNESS claude 0.0.0 {digest}\n"),
        )
        .unwrap();
        let instructions = agentfile::parse(&agentfile).unwrap();
        let grants = ap::approval::grants(&instructions, |text| {
            ap::paths::HostPath::resolve(text, &dir, &self.home)
        })
        .unwrap();
        let approved = self.root.join("approved-grants");
        fs::write(&approved, grants.to_string()).unwrap();
        let approve = format!("--approve={}", approved.display());
        let built = self.ap(&["build", &approve, dir.to_str().unwrap()]);
        assert_eq!(built.status.code(), Some(0), "{built:?}");
    }

    /// The static `ap`, with only `HOME`, `XDG_RUNTIME_DIR`, and
    /// `SSL_CERT_FILE` in its environment, which names the upstream's
    /// authority, under a timeout.
    fn command(&self) -> Command {
        let mut command = Command::new("timeout");
        command
            .args(["-k", "10", TIMEOUT])
            .arg(guest_binary::ap())
            .env_clear()
            .env("HOME", &self.home)
            .env("XDG_RUNTIME_DIR", &self.runtime)
            .env("SSL_CERT_FILE", self.root.join("upstream/ca.pem"))
            .stdin(Stdio::null());
        command
    }

    fn ap(&self, args: &[&str]) -> Output {
        self.command().args(args).output().unwrap()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.runtime);
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// What the guest runs, as `agent`, with `bash`. It asks the built-in MCP
/// server to launch Chromium, waits for DevTools on its port, and prints
/// what `/json/version` gives on one line. Then it opens a tab of its own,
/// so it needn't wait for Chromium's first, and drives it through
/// DevTools, with Node.js's WebSocket: Chromium sends `Authorization`, with
/// the placeholder in the secret's variable, on each request, and loads
/// `url`. The script prints the page's status, or why it failed.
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
#[test]
fn chromium_trusts_the_run_s_authority_and_serves_devtools() {
    let scratch = Scratch::new();
    let directory = scratch.root.join("upstream");
    let (_upstream, port) = upstream::start(&directory);
    let rule = format!("+https://host.ap.internal:{port}/allowed");
    scratch.build(
        "browser",
        &format!("NETWORK -\nNETWORK {rule}\nSECRET SECRET @host.ap.internal\n"),
    );

    let mut run = Started(
        scratch
            .command()
            .env("SECRET", VALUE)
            .args(["run", "browser", "-p", "Browse."])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut report = String::new();
    BufReader::new(run.0.stdout.take().unwrap())
        .read_line(&mut report)
        .unwrap();
    assert!(report.starts_with("{\"arguments\":"), "{report}");
    let listed = String::from_utf8(scratch.ap(&["ps"]).stdout).unwrap();
    let row = listed.lines().nth(1).expect("ap ps lists the run");
    let name = row.split_whitespace().next().unwrap().to_owned();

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
    // Chromium got the upstream's answer, a 404, so it trusted the
    // certificate that the proxy made with the run's authority.
    assert_eq!(
        lines.get(1),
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
