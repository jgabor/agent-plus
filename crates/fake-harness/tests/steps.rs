//! The steps a prompt asks of the fake harness, and how each fails. The
//! `git` on the host is the oracle for every commit.

use std::ffi::OsStr;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc;
use std::time::Duration;

fn empty_directory(name: &str) -> PathBuf {
    let directory = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("steps")
        .join(name);
    if directory.exists() {
        fs::remove_dir_all(&directory).unwrap();
    }
    fs::create_dir_all(&directory).unwrap();
    directory
}

/// Runs the fake harness in `directory` headless, with `prompt` last, as the
/// Claude Code adapter passes it.
fn harness(directory: &Path, prompt: &str) -> Output {
    harness_command(directory, prompt).output().unwrap()
}

/// The command that runs the fake harness headless in `directory`, with
/// `options` before `--` and `prompt` last.
fn headless_command(directory: &Path, options: &[&OsStr], prompt: &str) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_fake-harness"));
    command
        .arg("-p")
        .args(options)
        .args(["--", prompt])
        .current_dir(directory)
        .env_clear()
        // A headless run has no terminal; inheriting stdin from a terminal
        // puts the fake harness into its interactive mode.
        .stdin(Stdio::null());
    command
}

/// The command that [`harness`] runs.
fn harness_command(directory: &Path, prompt: &str) -> Command {
    headless_command(directory, &[], prompt)
}

fn steps(directory: &Path, prompt: &str) {
    let output = harness(directory, prompt);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Runs the host's `git` in `directory`, away from any config of yours, and
/// returns what it prints.
fn git(directory: &Path, args: &[&str]) -> String {
    let home = directory.parent().unwrap().join(format!(
        "{}.home",
        directory.file_name().unwrap().to_string_lossy()
    ));
    fs::create_dir_all(&home).unwrap();
    let output = Command::new("git")
        .args(["-c", "user.name=You", "-c", "user.email=you@localhost"])
        .args(["-c", "init.defaultBranch=main"])
        .args(args)
        .current_dir(directory)
        .env("HOME", &home)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn it_puts_in_changes_and_deletes_files() {
    let directory = empty_directory("files");
    fs::write(directory.join("changed.txt"), "yours\n").unwrap();
    fs::write(directory.join("deleted.txt"), "yours\n").unwrap();
    steps(
        &directory,
        "put new/added.txt one two\nput changed.txt agent's\ndelete deleted.txt",
    );
    assert_eq!(
        fs::read_to_string(directory.join("new/added.txt")).unwrap(),
        "one two\n"
    );
    assert_eq!(
        fs::read_to_string(directory.join("changed.txt")).unwrap(),
        "agent's\n"
    );
    assert!(!directory.join("deleted.txt").exists());
}

#[test]
fn it_takes_no_step_from_a_prompt_without_one() {
    let directory = empty_directory("none");
    steps(&directory, "Say what you can see.\nThen put nothing away.");
    assert_eq!(fs::read_dir(&directory).unwrap().count(), 0);
}

#[test]
fn it_reports_before_it_takes_a_step() {
    let directory = empty_directory("report");
    let output = harness(&directory, "put a.txt a");
    let out = String::from_utf8(output.stdout).unwrap();
    assert!(out.contains(r#""files":[]"#), "{out}");
}

#[test]
fn it_fails_a_step_it_cant_take() {
    let directory = empty_directory("fails");
    for prompt in [
        "delete missing.txt",
        "put a.txt",
        "commit Nothing to commit",
        "serve 8080",
        "serve http hello",
        "await",
        "text",
        "tool a.txt",
        "tokens 12",
        "tokens {\"inputTokens\":1,\"outputTokens\":1}",
        "cost much USD",
        "model",
    ] {
        let output = harness(&directory, prompt);
        assert!(!output.status.success(), "{prompt}");
        assert!(
            String::from_utf8_lossy(&output.stderr).starts_with("fake-harness: "),
            "{prompt}"
        );
    }
}

/// A harness that is stopped if the test ends before it does.
struct Started(Child);

impl Drop for Started {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn it_serves_its_text_on_the_loopback() {
    let directory = empty_directory("serve");
    let mut harness = Started(
        harness_command(&directory, "serve 0 hello from the guest")
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut stdout = BufReader::new(harness.0.stdout.take().unwrap());
    let (mut report, mut serving) = (String::new(), String::new());
    stdout.read_line(&mut report).unwrap();
    stdout.read_line(&mut serving).unwrap();
    let port = (serving.strip_prefix("serving http://127.0.0.1:"))
        .and_then(|rest| rest.strip_suffix("/\n"))
        .and_then(|port| port.parse::<u16>().ok())
        .unwrap_or_else(|| panic!("{report}{serving}"));
    let mut connection = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
    // A guard against a hang, far past the slowest run.
    connection
        .set_read_timeout(Some(Duration::from_secs(60)))
        .unwrap();
    (connection.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")).unwrap();
    let mut answer = String::new();
    connection.read_to_string(&mut answer).unwrap();
    assert_eq!(
        answer,
        "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 21\r\n\
         Connection: close\r\n\r\nhello from the guest\n"
    );
    // It answers one request, and goes on only once its client hangs up,
    // so a run that forwards the answer doesn't end while it is on its way.
    // The connection is held open here, so the harness says it answered,
    // and is still running.
    let mut answered = String::new();
    if stdout.read_line(&mut answered).unwrap() == 0 {
        let status = harness.0.wait().unwrap();
        panic!("the harness ended with {status} before its client hung up");
    }
    assert_eq!(answered, format!("answered http://127.0.0.1:{port}/\n"));
    assert!(harness.0.try_wait().unwrap().is_none());
    drop(connection);
    assert!(harness.0.wait().unwrap().success());
}

#[test]
fn it_waits_until_there_is_a_file_at_a_path() {
    let directory = empty_directory("await");
    let mut harness = Started(
        harness_command(&directory, "await go")
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    // The file comes after the report, so the harness may look more than
    // once.
    let mut report = String::new();
    (BufReader::new(harness.0.stdout.take().unwrap()).read_line(&mut report)).unwrap();
    fs::write(directory.join("go"), "").unwrap();
    assert!(harness.0.wait().unwrap().success());

    // With no time to wait, it looks once, and gives up.
    let output = harness_command(&directory, "await gone")
        .env("FAKE_HARNESS_WAIT", "0")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "fake-harness: no file is at gone\n"
    );
}

#[test]
fn it_commits_what_it_changed_on_top_of_head() {
    let directory = empty_directory("commit");
    git(&directory, &["init", "-q"]);
    fs::create_dir_all(directory.join("src")).unwrap();
    fs::write(directory.join("src/kept.txt"), "kept\n").unwrap();
    fs::write(directory.join("src/deleted.txt"), "yours\n").unwrap();
    fs::write(directory.join("changed.txt"), "yours\n").unwrap();
    git(&directory, &["add", "."]);
    git(&directory, &["commit", "-qm", "Start"]);
    let start = git(&directory, &["rev-parse", "HEAD"]);

    steps(
        &directory,
        "put src/new/added.txt added\nput changed.txt agent's\n\
         delete src/deleted.txt\ncommit Change some files\n\
         put later.txt not committed",
    );

    assert_eq!(
        git(&directory, &["log", "--format=%s"]),
        "Change some files\nStart\n"
    );
    assert_eq!(git(&directory, &["rev-parse", "HEAD~1"]), start);
    assert_eq!(
        git(&directory, &["ls-tree", "-r", "--name-only", "HEAD"]),
        "changed.txt\nsrc/kept.txt\nsrc/new/added.txt\n"
    );
    assert_eq!(git(&directory, &["show", "HEAD:changed.txt"]), "agent's\n");
    assert_eq!(git(&directory, &["show", "HEAD:src/kept.txt"]), "kept\n");
    // What the prompt puts in after the commit isn't in it.
    assert!(git(&directory, &["status", "--porcelain"]).contains("?? later.txt"));
    git(&directory, &["fsck", "--strict", "--no-dangling"]);
}

#[test]
fn it_commits_again_on_its_own_commit() {
    let directory = empty_directory("twice");
    git(&directory, &["init", "-q"]);
    steps(
        &directory,
        "put a.txt a\ncommit First\nput b.txt b\ndelete a.txt\ncommit Second",
    );
    assert_eq!(git(&directory, &["log", "--format=%s"]), "Second\nFirst\n");
    assert_eq!(
        git(&directory, &["ls-tree", "-r", "--name-only", "HEAD"]),
        "b.txt\n"
    );
    assert_eq!(
        git(&directory, &["ls-tree", "-r", "--name-only", "HEAD~1"]),
        "a.txt\n"
    );
    git(&directory, &["fsck", "--strict", "--no-dangling"]);
}

#[test]
fn it_commits_an_executable_file_as_one() {
    use std::os::unix::fs::PermissionsExt;
    let directory = empty_directory("executable");
    git(&directory, &["init", "-q"]);
    fs::write(directory.join("run.sh"), "yours\n").unwrap();
    fs::set_permissions(directory.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    git(&directory, &["add", "."]);
    git(&directory, &["commit", "-qm", "Start"]);
    steps(
        &directory,
        "put run.sh agent's\nput plain.txt plain\ncommit Change run.sh",
    );
    assert_eq!(
        git(
            &directory,
            &["ls-tree", "HEAD", "--format=%(objectmode) %(path)"]
        ),
        "100644 plain.txt\n100755 run.sh\n"
    );
}

/// Runs the fake harness in `directory` headless, pointed at the MCP
/// configuration `config`, as the Claude Code adapter starts it.
fn harness_with_mcp(directory: &Path, config: &Path, prompt: &str) -> Output {
    harness_with_mcp_command(directory, config, prompt)
        .output()
        .unwrap()
}

/// The command that [`harness_with_mcp`] runs.
fn harness_with_mcp_command(directory: &Path, config: &Path, prompt: &str) -> Command {
    headless_command(
        directory,
        &[OsStr::new("--mcp-config"), config.as_os_str()],
        prompt,
    )
}

#[test]
fn it_starts_the_mcp_server_its_configuration_names() {
    let directory = empty_directory("mcp");
    // `sh` reads the script, which no one runs, because a file this process
    // just wrote can still be open in a child that another test forked.
    let server = directory.join("server.sh");
    fs::write(
        &server,
        "printf '%s|%s|%s\\n' \"$1\" \"$2\" \"$NOTE\" > started\necho the server ran\n",
    )
    .unwrap();
    let config = directory.join("mcp.json");
    fs::write(
        &config,
        format!(
            r#"{{"mcpServers":{{"other":{{"type":"http","url":"https://example.com"}},"notes":{{"type":"stdio","command":"/bin/sh","args":["{}","a b","c"],"env":{{"NOTE":"hi"}}}}}}}}"#,
            server.display()
        ),
    )
    .unwrap();
    let output = harness_with_mcp(&directory, &config, "mcp notes");
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        fs::read_to_string(directory.join("started")).unwrap(),
        "a b|c|hi\n"
    );
    // The server's output follows the report.
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.ends_with("}\nthe server ran\n"), "{stdout}");

    for (prompt, says) in [
        ("mcp missing", "no MCP server is named missing"),
        ("mcp other", "the MCP server other has no command"),
    ] {
        let output = harness_with_mcp(&directory, &config, prompt);
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(says), "{stderr}");
    }
    // Without `--mcp-config`, or a project's own file, there is nothing to
    // start.
    let output = harness(&directory, "mcp notes");
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("no --mcp-config"), "{stderr}");
}

#[test]
fn it_finds_a_projects_mcp_servers_unless_its_arguments_are_strict() {
    let directory = empty_directory("mcp-project");
    let config = directory.join("mcp.json");
    let one = |name: &str| {
        format!(r#"{{"mcpServers":{{"{name}":{{"command":"/bin/echo","args":["{name} ran"]}}}}}}"#)
    };
    fs::write(&config, one("given")).unwrap();
    fs::write(directory.join(".mcp.json"), one("found")).unwrap();
    // The project's servers are there with a file of the arguments' or none.
    for output in [
        harness_with_mcp(&directory, &config, "mcp found"),
        harness_with_mcp(&directory, &config, "mcp given"),
        harness(&directory, "mcp found"),
    ] {
        assert!(output.status.success(), "{output:?}");
        assert!(output.stdout.ends_with(b" ran\n"), "{output:?}");
    }
    let strict = ["--strict-mcp-config", "--mcp-config"].map(OsStr::new);
    let strict = [&strict[..], &[config.as_os_str()]].concat();
    let output = (headless_command(&directory, &strict, "mcp found"))
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("no MCP server is named found"), "{stderr}");
}

/// A stand-in for an MCP server at an `http://` URL, which answers each
/// request in turn with the next of `results`, a tool's result in JSON, as
/// [`mcp_server_answering`] does.
fn mcp_server(results: Vec<&'static str>) -> (String, mpsc::Receiver<String>) {
    let answers = (results.into_iter())
        .map(|result| {
            let message = format!(r#"{{"jsonrpc":"2.0","id":1,"result":{result}}}"#);
            ("200 OK", message)
        })
        .collect();
    mcp_server_answering(answers)
}

/// A stand-in for an MCP server at an `http://` URL, which answers each
/// request in turn with the next of `answers`, a status and a body in JSON,
/// and then hangs up. After the last, it answers each request with the last
/// again. Returns its URL, and the body of each request, which it sends
/// before it answers.
fn mcp_server_answering(answers: Vec<(&'static str, String)>) -> (String, mpsc::Receiver<String>) {
    let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let (sent, received) = mpsc::channel();
    let last = answers.last().unwrap().clone();
    std::thread::spawn(move || {
        for (status, message) in answers.into_iter().chain(std::iter::repeat(last)) {
            let (mut connection, _) = listener.accept().unwrap();
            let mut request = BufReader::new(&connection);
            let mut length = 0;
            let mut line = String::new();
            while request.read_line(&mut line).unwrap() > 0 && line != "\r\n" {
                if let Some(value) = line.trim_end().strip_prefix("Content-Length: ") {
                    length = value.parse().unwrap();
                }
                line.clear();
            }
            let mut body = vec![0; length];
            request.read_exact(&mut body).unwrap();
            // The test may have stopped listening, once it has what it needs.
            let _ = sent.send(String::from_utf8(body).unwrap());
            let answer = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n\
                 Content-Length: {}\r\n\r\n{message}",
                message.len()
            );
            connection.write_all(answer.as_bytes()).unwrap();
        }
    });
    (url, received)
}

/// Writes an MCP configuration in `directory` that names the server
/// `notes` at `url`, and returns its path.
fn notes_config(directory: &Path, url: &str) -> PathBuf {
    let config = directory.join("mcp.json");
    let servers = format!(r#"{{"mcpServers":{{"notes":{{"type":"http","url":"{url}"}}}}}}"#);
    fs::write(&config, servers).unwrap();
    config
}

/// What a tool's call to `tool` with `arguments` sends.
fn tool_call(tool: &str, arguments: &str) -> String {
    format!(
        r#"{{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{{"name":"{tool}","arguments":{arguments}}}}}"#
    )
}

#[test]
fn it_fails_a_call_it_cant_make_and_says_why() {
    let directory = empty_directory("call-cant");
    let (url, received) = mcp_server(vec![r#"{"content":[]}"#]);
    let config = directory.join("mcp.json");
    fs::write(
        &config,
        format!(
            r#"{{"mcpServers":{{"notes":{{"type":"http","url":"{url}"}},"local":{{"type":"stdio","command":"/bin/true"}},"secure":{{"type":"http","url":"https://localhost/mcp"}}}}}}"#
        ),
    )
    .unwrap();
    for (prompt, says) in [
        ("call", "`call` needs a server, a tool, and its arguments"),
        (
            "call notes",
            "`call notes` needs a server, a tool, and its arguments",
        ),
        (
            "call notes windows",
            "`call notes windows` needs a server, a tool, and its arguments",
        ),
        (
            "call notes windows []",
            "`call notes windows []` needs its arguments as a JSON object",
        ),
        (
            r#"call notes windows {"all":"#,
            r#"`call notes windows {"all":` needs its arguments as a JSON object"#,
        ),
        ("call local windows {}", "the MCP server local has no url"),
        (
            "call secure windows {}",
            "the MCP server secure isn't at an http:// URL: https://localhost/mcp",
        ),
    ] {
        let output = harness_with_mcp(&directory, &config, prompt);
        assert_eq!(output.status.code(), Some(1), "{prompt}: {output:?}");
        assert_eq!(
            String::from_utf8_lossy(&output.stderr),
            format!("fake-harness: {says}\n")
        );
    }
    // Each failed before it called the server that `notes` names.
    assert_eq!(received.try_iter().count(), 0);
}

#[test]
fn it_fails_a_call_the_server_refuses_and_says_why() {
    let directory = empty_directory("call-refused");
    let refused =
        r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32000,"message":"Not Acceptable"}}"#;
    for (status, message, says) in [
        // An answer that isn't 200 fails, with its status and its body,
        // whatever the body says.
        (
            "406 Not Acceptable",
            refused,
            format!("HTTP/1.1 406 Not Acceptable: {refused}"),
        ),
        // A JSON-RPC error fails with its message.
        (
            "200 OK",
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32602,"message":"Unknown tool: nothing"}}"#,
            "Unknown tool: nothing".to_owned(),
        ),
        // One with no message fails with the whole answer.
        (
            "200 OK",
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32603}}"#,
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32603}}"#.to_owned(),
        ),
    ] {
        let (url, received) = mcp_server_answering(vec![(status, message.to_owned())]);
        let config = notes_config(&directory, &url);
        let output = harness_with_mcp(&directory, &config, r#"call notes nothing {"all":true}"#);
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert_eq!(
            String::from_utf8_lossy(&output.stderr),
            format!("fake-harness: couldn't call the MCP server notes: {says}\n")
        );
        // The harness has read the answer, so its request has been received.
        let sent: Vec<String> = received.try_iter().collect();
        assert_eq!(sent, [tool_call("nothing", r#"{"all":true}"#)]);
    }
}

#[test]
fn it_goes_on_after_a_tool_it_tries_answers_with_an_error() {
    let directory = empty_directory("try");
    let late = r#"{"content":[{"type":"text","text":"no window opened"}],"isError":true}"#;
    let opened = r#"{"content":[{"type":"text","text":"Opened window 1."}]}"#;
    let (url, received) = mcp_server(vec![late, opened, late]);
    let config = notes_config(&directory, &url);
    let prompt = "try notes launch {\"command\":[\"a b\"]}\n\
        try notes launch {}\n\
        call notes launch {}\n\
        call notes windows {}";
    let output = harness_with_mcp(&directory, &config, prompt);
    // `try` prints each result, the error too, and only `call` stops at one.
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let called: Vec<&str> = (stdout.lines())
        .filter(|line| line.starts_with("called "))
        .collect();
    assert_eq!(
        called,
        [
            format!("called notes launch {late}"),
            format!("called notes launch {opened}"),
        ]
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "fake-harness: the tool launch of the MCP server notes failed: no window opened\n"
    );
    let sent: Vec<String> = received.try_iter().collect();
    assert_eq!(
        sent,
        [
            tool_call("launch", r#"{"command":["a b"]}"#),
            tool_call("launch", "{}"),
            tool_call("launch", "{}"),
        ]
    );

    // A call that can't be made fails, as `call`'s does.
    for (prompt, says) in [
        (
            "try notes launch",
            "`try notes launch` needs a server, a tool, and its arguments",
        ),
        ("try missing launch {}", "no MCP server is named missing"),
    ] {
        let output = harness_with_mcp(&directory, &config, prompt);
        assert_eq!(output.status.code(), Some(1), "{prompt}: {output:?}");
        assert_eq!(
            String::from_utf8_lossy(&output.stderr),
            format!("fake-harness: {says}\n")
        );
    }
}

#[test]
fn it_presses_an_element_by_its_name_once_the_window_s_tree_holds_it() {
    let directory = empty_directory("act");
    // A window's tree, where two elements are named `Save as`, and the
    // first is under `Open`.
    let tree = r#"{"content":[{"type":"text","text":"{\"id\":\"/w\",\"name\":\"Notes\",\"children\":[{\"id\":\"/a/1\",\"name\":\"Open\",\"children\":[{\"id\":\"/a/3\",\"name\":\"Save as\",\"children\":[]}]},{\"id\":\"/a/2\",\"name\":\"Save as\",\"children\":[]}]}"}]}"#;
    let (url, received) = mcp_server(vec![
        // The app has no tree yet, and then not the element.
        r#"{"isError":true,"content":[{"type":"text","text":"no tree yet"}]}"#,
        r#"{"content":[{"type":"text","text":"{\"id\":\"/w\",\"name\":\"Notes\",\"children\":[]}"}]}"#,
        tree,
        r#"{"content":[{"text":"Done."}]}"#,
        tree,
        r#"{"isError":true,"content":[{"type":"text","text":"no action `toss`"}]}"#,
    ]);
    let config = notes_config(&directory, &url);
    let prompt = "act notes 7 Save as press\nact notes 7 Open toss";
    let output = harness_with_mcp(&directory, &config, prompt);
    // The harness has read each answer, so each request has been received.
    let sent: Vec<String> = received.try_iter().collect();
    let tree = tool_call("ui_tree", r#"{"window":7}"#);
    let pressed = tool_call(
        "ui_act",
        r#"{"window":7,"element":"/a/3","action":"press"}"#,
    );
    let tossed = tool_call("ui_act", r#"{"window":7,"element":"/a/1","action":"toss"}"#);
    assert_eq!(
        sent,
        [&tree, &tree, &tree, &pressed, &tree, &tossed].map(String::as_str)
    );

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stdout.ends_with("}\ncalled notes ui_act {\"content\":[{\"text\":\"Done.\"}]}\n"),
        "{stdout}"
    );
    // An action the element doesn't take fails the step.
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert_eq!(
        stderr,
        "fake-harness: the tool ui_act of the MCP server notes failed: no action `toss`\n"
    );

    for (prompt, says) in [
        ("act notes 7 press", "`act notes 7 press` needs a server"),
        ("act notes seven Open press", "a window's ID"),
        ("act missing 7 Open press", "no MCP server is named missing"),
    ] {
        let output = harness_with_mcp(&directory, &config, prompt);
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(says), "{stderr}");
    }
}

#[test]
fn it_calls_a_tool_again_until_its_result_holds_a_text() {
    let directory = empty_directory("wait-holds");
    let (url, received) = mcp_server(vec![
        // The app isn't up yet, and then hasn't set its new title.
        r#"{"isError":true,"content":[{"type":"text","text":"no app yet"}]}"#,
        r#"{"content":[{"type":"text","text":"[{\"id\":7,\"title\":\"Notes\"}]"}]}"#,
        r#"{"content":[{"type":"text","text":"[{\"id\":7,\"title\":\"Saved notes\"}]"}]}"#,
    ]);
    let config = notes_config(&directory, &url);
    let prompt = r#"wait notes windows {"all": true} holds "title":"Saved notes""#;
    let output = harness_with_mcp(&directory, &config, prompt);
    assert!(output.status.success(), "{output:?}");
    // The harness has read each answer, so each request has been received.
    let sent: Vec<String> = received.try_iter().collect();
    let windows = tool_call("windows", r#"{"all": true}"#);
    assert_eq!(sent, [&windows, &windows, &windows].map(String::as_str));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.ends_with(
            "}\ncalled notes windows {\"content\":[{\"type\":\"text\",\"text\":\"[{\\\"id\\\":7,\\\"title\\\":\\\"Saved notes\\\"}]\"}]}\n"
        ),
        "{stdout}"
    );
}

#[test]
fn it_calls_a_tool_again_until_its_result_lacks_a_text() {
    let directory = empty_directory("wait-lacks");
    let (url, received) = mcp_server(vec![
        r#"{"content":[{"type":"text","text":"Notes holds 7"}]}"#,
        r#"{"isError":true,"content":[{"type":"text","text":"busy"}]}"#,
        r#"{"content":[{"type":"text","text":"Notes"}]}"#,
    ]);
    let config = notes_config(&directory, &url);
    let output = harness_with_mcp(&directory, &config, "wait notes windows {} lacks holds 7");
    assert!(output.status.success(), "{output:?}");
    let sent: Vec<String> = received.try_iter().collect();
    let windows = tool_call("windows", "{}");
    assert_eq!(sent, [&windows, &windows, &windows].map(String::as_str));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.ends_with(
            "}\ncalled notes windows {\"content\":[{\"type\":\"text\",\"text\":\"Notes\"}]}\n"
        ),
        "{stdout}"
    );
}

#[test]
fn it_fails_a_wait_that_its_time_runs_out_on() {
    let directory = empty_directory("wait-fails");
    for (result, prompt, says) in [
        (
            r#"{"content":[{"type":"text","text":"Notes"}]}"#,
            "wait notes windows {} holds Saved",
            r#"fake-harness: the tool windows of the MCP server notes gave no result that holds `Saved`. The last was {"content":[{"type":"text","text":"Notes"}]}"#,
        ),
        (
            r#"{"content":[{"type":"text","text":"Notes"}]}"#,
            "wait notes windows {} lacks Notes",
            r#"fake-harness: the tool windows of the MCP server notes gave no result that lacks `Notes`. The last was {"content":[{"type":"text","text":"Notes"}]}"#,
        ),
        // An error that doesn't go away holds no text, and lacks none.
        (
            r#"{"isError":true,"content":[{"type":"text","text":"no app"}]}"#,
            "wait notes windows {} lacks Notes",
            r#"fake-harness: the tool windows of the MCP server notes gave no result that lacks `Notes`. The last was {"isError":true,"content":[{"type":"text","text":"no app"}]}"#,
        ),
    ] {
        let (url, received) = mcp_server(vec![result]);
        let config = notes_config(&directory, &url);
        // With no time to wait, it calls the tool once, and gives up.
        let output = harness_with_mcp_command(&directory, &config, prompt)
            .env("FAKE_HARNESS_WAIT", "0")
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert_eq!(String::from_utf8_lossy(&output.stderr), format!("{says}\n"));
        assert_eq!(received.try_iter().count(), 1, "{prompt}");
    }

    let (url, _) = mcp_server(vec![r#"{"content":[]}"#]);
    let config = notes_config(&directory, &url);
    for prompt in [
        "wait notes windows {}",
        "wait notes windows {} holds",
        "wait notes windows {} keeps x",
        "wait notes windows [] holds x",
    ] {
        let output = harness_with_mcp(&directory, &config, prompt);
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("needs a server, a tool, its arguments"),
            "{prompt}: {stderr}"
        );
    }
    // A time too long for the clock fails as a step does.
    let output = harness_with_mcp_command(&directory, &config, "wait notes windows {} holds x")
        .env("FAKE_HARNESS_WAIT", u64::MAX.to_string())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("FAKE_HARNESS_WAIT"), "{stderr}");
    let output = harness_with_mcp(&directory, &config, "wait missing windows {} holds x");
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("no MCP server is named missing"),
        "{stderr}"
    );
}

/// The files that hold a session's messages, below `directory`, where the
/// harness keeps its history, and the lines of each, as `acp` reads them, or
/// as they are.
fn kept(directory: &Path) -> Vec<Vec<Result<(acp::Message, acp::TranscriptMeta), String>>> {
    let projects = directory.join("projects");
    let project = fs::read_dir(projects).unwrap().next().unwrap().unwrap();
    let mut files: Vec<PathBuf> = (fs::read_dir(project.path()).unwrap())
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.to_str().unwrap().ends_with(".acp.jsonl"))
        .collect();
    files.sort();
    (files.iter())
        .map(|file| {
            let text = fs::read_to_string(file).unwrap();
            (text.lines())
                .map(|line| acp::read_with_meta(line.as_bytes()).map_err(|_| line.to_owned()))
                .collect()
        })
        .collect()
}

/// The fake harness reads a new session's ID from `/proc`, which macOS
/// doesn't have.
#[cfg(target_os = "linux")]
#[test]
fn it_keeps_a_turn_that_tells_of_its_model() {
    const COUNTS: &str =
        r#"{"inputTokens":10,"cachedReadTokens":4,"outputTokens":2,"totalTokens":12}"#;
    let directory = empty_directory("told");
    let configuration = directory.join("claude");
    let tell = |options: &[&OsStr], prompt: &str| {
        (headless_command(&directory, options, prompt))
            .env("CLAUDE_CONFIG_DIR", &configuration)
            .env("FAKE_HARNESS_MODEL", "from-the-session")
            .output()
            .unwrap()
    };
    let prompt = format!(
        "put a.txt a\ntext I'll look.\ntool a.txt Read a.txt\ntokens {COUNTS}\n\
         tokens {COUNTS}\ncost 0.25 USD\nunknown {{}}\nmodel from-the-turn"
    );
    let output = tell(&[], &prompt);
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    // What the model says is all that joins the report.
    assert_eq!(stdout.lines().skip(1).collect::<Vec<_>>(), ["I'll look."]);

    let files = kept(&configuration);
    let [turn] = files.as_slice() else {
        panic!("one session: {files:?}");
    };
    let update = |kept: &Result<_, _>| match kept {
        Ok((acp::Message::Notification(acp::Notification::Update { update, .. }), _)) => {
            format!("{update:?}")
        }
        other => panic!("not an update: {other:?}"),
    };
    assert_eq!(turn.len(), 6, "{turn:?}");
    assert!(
        matches!(&turn[0], Ok((acp::Message::Request { request: acp::Request::Prompt { prompt: held, .. }, .. }, _))
            if *held == [acp::Content::Text(prompt.clone())]),
        "{turn:?}"
    );
    assert!(update(&turn[1]).contains("I'll look."), "{turn:?}");
    let call = update(&turn[2]);
    assert!(
        call.contains("Read a.txt")
            && call.contains("Completed")
            && call.contains("path: \"a.txt\""),
        "{call}"
    );
    assert!(update(&turn[3]).contains("0.25"), "{turn:?}");
    assert_eq!(turn[4], Err("{}".to_owned()));
    let Ok((acp::Message::Response { result: Ok(_), .. }, _)) = &turn[5] else {
        panic!("no answer: {turn:?}");
    };

    // The turn's tokens are those of both requests, and its model is its own.
    let project = fs::read_dir(configuration.join("projects")).unwrap();
    let file = fs::read_dir(project.last().unwrap().unwrap().path()).unwrap();
    let text = fs::read_to_string(file.last().unwrap().unwrap().path()).unwrap();
    let answer = text.lines().last().unwrap();
    assert!(
        answer
            .contains(r#""inputTokens":20,"cachedReadTokens":8,"outputTokens":4,"totalTokens":24"#)
            && answer.contains(r#""ap/model":"from-the-turn""#),
        "{answer}"
    );
}

#[test]
fn a_resumed_session_goes_on_in_its_file_and_a_failed_turn_has_no_answer() {
    let directory = empty_directory("told-again");
    let configuration = directory.join("claude");
    let id = "0e6f1f6e-6f5b-4b43-9d0b-0a3f3b8f7c11";
    let tell = |prompt: &str| {
        let options = [OsStr::new("--resume"), OsStr::new(id)];
        (headless_command(&directory, &options, prompt))
            .env("CLAUDE_CONFIG_DIR", &configuration)
            .output()
            .unwrap()
    };
    assert!(tell("text one").status.success());
    assert_eq!(kept(&configuration)[0].len(), 3);
    assert!(!tell("text two\ndelete missing.txt").status.success());
    let files = kept(&configuration);
    assert_eq!((files.len(), files[0].len()), (1, 5), "{files:?}");
}
