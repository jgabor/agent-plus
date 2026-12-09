//! A stand-in for a tool of yours, or for an editor, which speaks the
//! control API to `ap`. T1 checks and the journey run it on your host.
//!
//! `fake-client <socket>` connects to the Unix socket at `<socket>`, as a
//! client of `ap api` does. `fake-client -- <command> [<arg>...]` starts the
//! command, and speaks on its standard input and output, as an editor speaks
//! to `ap acp`.
//!
//! It reads a script on its standard input, one ACP message per line, and
//! sends each line as it is, but that `{session}` becomes the ID of the last
//! session that the answer to a `session/new` named. After a request, it
//! reads until the request's answer, so that the next line can use what the
//! answer said. It prints each line it gets on its standard output, as it
//! got it, once it gets it.
//!
//! At the end of the script, it ends what it sends, prints what it gets
//! until the other side hangs up, and exits 0, or with the command's status.
//! It fails with status 1, and says why on standard error, when it can't
//! reach the other side, or the other side hangs up before it answers a
//! request.

use std::env;
use std::ffi::OsString;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::os::unix::process::ExitStatusExt;
use std::process::{Child, Command, ExitCode, Stdio};

use extensions::json::{self, Value};

/// What a script writes where the ID of the last session belongs.
const SESSION: &str = "{session}";

const USAGE: &str = "usage: fake-client <socket>\n       fake-client -- <command> [<arg>...]";

fn main() -> ExitCode {
    match run(&env::args_os().skip(1).collect::<Vec<_>>()) {
        Ok(status) => ExitCode::from(status),
        Err(why) => {
            eprintln!("fake-client: {why}");
            ExitCode::FAILURE
        }
    }
}

/// The other side: where the client's lines go, where the lines it gets
/// come from, and the command, if it started one.
struct Server {
    to: Box<dyn Write>,
    from: BufReader<Box<dyn Read>>,
    command: Option<Child>,
}

/// A socket's sending side, which ends when it drops, though the socket
/// still reads.
struct Sending(UnixStream);

impl Write for Sending {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

impl Drop for Sending {
    fn drop(&mut self) {
        let _ = self.0.shutdown(Shutdown::Write);
    }
}

/// Reaches the other side that `args` name.
fn connect(args: &[OsString]) -> Result<Server, String> {
    match args {
        [dash, command, rest @ ..] if dash == "--" => {
            let mut child = Command::new(command)
                .args(rest)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .map_err(|error| format!("can't start {}: {error}", command.display()))?;
            let (Some(to), Some(from)) = (child.stdin.take(), child.stdout.take()) else {
                return Err(format!("can't start {}", command.display()));
            };
            Ok(Server {
                to: Box::new(to),
                from: BufReader::new(Box::new(from)),
                command: Some(child),
            })
        }
        [socket] if socket != "--" => {
            let connect = |error| format!("can't connect to {}: {error}", socket.display());
            let stream = UnixStream::connect(socket).map_err(connect)?;
            let to = stream.try_clone().map_err(connect)?;
            Ok(Server {
                to: Box::new(Sending(to)),
                from: BufReader::new(Box::new(stream)),
                command: None,
            })
        }
        _ => Err(USAGE.to_owned()),
    }
}

/// Runs the script on standard input, and returns the status to exit with.
fn run(args: &[OsString]) -> Result<u8, String> {
    let Server {
        mut to,
        mut from,
        command,
    } = connect(args)?;
    let mut stdout = io::stdout().lock();
    let mut session = String::new();
    for line in io::stdin().lock().lines() {
        let line = line.map_err(|error| format!("can't read the script: {error}"))?;
        let line = line.replace(SESSION, &session);
        (to.write_all(line.as_bytes()))
            .and_then(|()| to.write_all(b"\n"))
            .and_then(|()| to.flush())
            .map_err(|error| format!("can't send {line}: {error}"))?;
        let Some(id) = json::parse(&line).and_then(request_id) else {
            continue;
        };
        loop {
            let got = (next(&mut from)?)
                .ok_or_else(|| format!("the other side hung up before it answered {line}"))?;
            print(&mut stdout, &got)?;
            let Some(message) = std::str::from_utf8(&got).ok().and_then(json::parse) else {
                continue;
            };
            if message.get("id") == Some(&id) && message.get("method").is_none() {
                let result = message.get("result");
                let started = result.and_then(|result| result.get("sessionId"));
                if let Some(started) = started.and_then(Value::as_str) {
                    started.clone_into(&mut session);
                }
                break;
            }
        }
    }
    drop(to);
    while let Some(got) = next(&mut from)? {
        print(&mut stdout, &got)?;
    }
    let Some(mut command) = command else {
        return Ok(0);
    };
    let status =
        (command.wait()).map_err(|error| format!("can't wait for the command: {error}"))?;
    let signalled = status.signal().map(|signal| 128 + signal);
    Ok(status.code().or(signalled).map_or(1, |code| code as u8))
}

/// The ID of `message`, if it is a request.
fn request_id(message: Value) -> Option<Value> {
    message.get("method")?;
    message.get("id").cloned()
}

/// The next line the other side sends, without its line feed, or `None` once
/// it hangs up.
fn next(from: &mut impl BufRead) -> Result<Option<Vec<u8>>, String> {
    let mut line = Vec::new();
    let read = (from.read_until(b'\n', &mut line))
        .map_err(|error| format!("can't read from the other side: {error}"))?;
    if read == 0 {
        return Ok(None);
    }
    if line.last() == Some(&b'\n') {
        line.pop();
    }
    Ok(Some(line))
}

/// Prints `line` and a line feed, at once.
fn print(stdout: &mut impl Write, line: &[u8]) -> Result<(), String> {
    (stdout.write_all(line))
        .and_then(|()| stdout.write_all(b"\n"))
        .and_then(|()| stdout.flush())
        .map_err(|error| format!("can't print what it got: {error}"))
}
