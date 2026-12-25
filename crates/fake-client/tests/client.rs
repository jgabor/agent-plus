//! The fake client, against a server that this test plays: on a socket, as
//! `ap api` serves one, and as a command, as `ap acp` runs.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::thread;

/// A socket of this test's own, at a short path, because a socket's path
/// holds about 108 bytes.
fn socket(name: &str) -> (PathBuf, UnixListener) {
    let path = std::env::temp_dir().join(format!("fake-client-{name}-{}", std::process::id()));
    let _ = fs::remove_file(&path);
    let listener = UnixListener::bind(&path).unwrap();
    (path, listener)
}

/// The fake client with `args`, which reads `script`, and what it did.
fn client(args: &[&str], script: &str) -> Output {
    let mut client = Command::new(env!("CARGO_BIN_EXE_fake-client"))
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = client.stdin.take().unwrap();
    stdin.write_all(script.as_bytes()).unwrap();
    drop(stdin);
    client.wait_with_output().unwrap()
}

#[test]
fn it_sends_each_line_waits_for_each_answer_and_prints_what_it_got() {
    let (path, listener) = socket("lines");
    let server = thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut lines = BufReader::new(stream.try_clone().unwrap()).lines();
        let mut stream = stream;
        let mut got = Vec::new();
        got.push(lines.next().unwrap().unwrap());
        // An update first, then the answer, which names a session.
        writeln!(
            stream,
            r#"{{"jsonrpc":"2.0","method":"session/update","params":{{}}}}"#
        )
        .unwrap();
        writeln!(
            stream,
            r#"{{"jsonrpc":"2.0","id":1,"result":{{"sessionId":"k3x9"}}}}"#
        )
        .unwrap();
        // The next request names the session, once the answer came.
        got.push(lines.next().unwrap().unwrap());
        writeln!(stream, r#"{{"jsonrpc":"2.0","id":"two","result":{{}}}}"#).unwrap();
        // A notification waits for no answer, and then the script ends.
        got.push(lines.next().unwrap().unwrap());
        assert!(lines.next().is_none());
        writeln!(stream, r#"{{"after":"the script"}}"#).unwrap();
        got
    });
    let script = [
        r#"{"jsonrpc":"2.0","id":1,"method":"session/new","params":{}}"#,
        r#"{"jsonrpc":"2.0","id":"two","method":"session/prompt","params":{"sessionId":"{session}"}}"#,
        r#"{"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"{session}"}}"#,
    ]
    .map(|line| format!("{line}\n"))
    .concat();
    let output = client(&[path.to_str().unwrap()], &script);
    let _ = fs::remove_file(&path);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "{\"jsonrpc\":\"2.0\",\"method\":\"session/update\",\"params\":{}}\n\
         {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"sessionId\":\"k3x9\"}}\n\
         {\"jsonrpc\":\"2.0\",\"id\":\"two\",\"result\":{}}\n\
         {\"after\":\"the script\"}\n"
    );
    assert_eq!(
        server.join().unwrap(),
        [
            r#"{"jsonrpc":"2.0","id":1,"method":"session/new","params":{}}"#,
            r#"{"jsonrpc":"2.0","id":"two","method":"session/prompt","params":{"sessionId":"k3x9"}}"#,
            r#"{"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"k3x9"}}"#,
        ]
    );
}

#[test]
fn it_speaks_to_a_command_and_exits_with_its_status() {
    // The command echoes the request in a line of its own, answers it, and
    // exits with 3 once its input ends.
    let command = r#"read request
printf '{"echo":%s}\n' "$request"
printf '{"jsonrpc":"2.0","id":7,"result":{}}\n'
read rest
exit 3"#;
    let output = client(
        &["--", "sh", "-c", command],
        "{\"jsonrpc\":\"2.0\",\"id\":7,\"method\":\"_ap/runs\",\"params\":{}}\n",
    );
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "{\"echo\":{\"jsonrpc\":\"2.0\",\"id\":7,\"method\":\"_ap/runs\",\"params\":{}}}\n\
         {\"jsonrpc\":\"2.0\",\"id\":7,\"result\":{}}\n"
    );
}

#[test]
fn it_exits_with_128_and_the_signal_that_ends_its_command() {
    // SIGKILL is 9, and no process can ignore it.
    let output = client(&["--", "sh", "-c", "kill -KILL $$"], "");
    assert_eq!(output.status.code(), Some(128 + 9), "{output:?}");
}

#[test]
fn it_fails_when_the_server_hangs_up_before_it_answers() {
    let (path, listener) = socket("hangs-up");
    let server = thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut request = String::new();
        BufReader::new(stream).read_line(&mut request).unwrap();
    });
    let output = client(
        &[path.to_str().unwrap()],
        "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{}}\n",
    );
    server.join().unwrap();
    let _ = fs::remove_file(&path);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("hung up before it answered"), "{stderr}");
}
