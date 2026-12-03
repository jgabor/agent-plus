//! The steps a prompt asks of the fake harness: putting in, changing, and
//! deleting files, and committing. The `git` on the host is the oracle for
//! every commit.

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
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
    Command::new(env!("CARGO_BIN_EXE_fake-harness"))
        .args(["-p", "--", prompt])
        .current_dir(directory)
        .env_clear()
        .output()
        .unwrap()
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
        Command::new(env!("CARGO_BIN_EXE_fake-harness"))
            .args(["-p", "--", "serve 0 hello from the guest"])
            .current_dir(&directory)
            .env_clear()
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
    Command::new(env!("CARGO_BIN_EXE_fake-harness"))
        .arg("-p")
        .arg("--mcp-config")
        .arg(config)
        .args(["--", prompt])
        .current_dir(directory)
        .env_clear()
        .output()
        .unwrap()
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
    // Without `--mcp-config`, there is nothing to start.
    let output = harness(&directory, "mcp notes");
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("no --mcp-config"), "{stderr}");
}
