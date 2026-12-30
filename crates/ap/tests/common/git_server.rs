//! A git server on loopback, over HTTPS, for the tests that fetch a remote
//! source. The host's `git http-backend` serves git's smart HTTP protocol for
//! the repositories under a directory, so what `ap` fetches is what a real
//! server sends. It records what each request sent, so a check can tell that a
//! build made none, which ones had credentials, and what `git` asked for.

use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use rustls::{ServerConfig, ServerConnection, StreamOwned};

/// Who a server lets fetch.
#[derive(Clone, Copy)]
pub enum Access {
    Public,
    /// Everyone, and each list of a repository's refs starts with this many
    /// more, which [`write_refs`] writes.
    ManyRefs(u32),
    /// No one. Every request gets a 401, as a host answers for a private
    /// repository when a client sends no credentials.
    Private,
    /// No one. Every request gets a 401 that asks for a Kerberos ticket.
    Kerberos,
    /// A client that sends this `Authorization` header. Any other request
    /// gets a 401.
    Password(&'static str),
    /// As [`Access::Password`], and git answers as if each client had asked
    /// for the packfile URIs that the repository's configuration names.
    PackfileUris(&'static str),
    /// No one. Every request gets a 403, as a host answers a client that it
    /// refuses for a reason other than its credentials.
    Forbidden,
    /// No one. Every request gets a 302 to the same path on the server at
    /// this port, which is another host to git.
    Redirect(u16),
}

/// What a request sent: its `Authorization` header, and its body.
type Sent = (Option<String>, Vec<u8>);

/// A server whose thread ends with the test process.
pub struct GitServer {
    pub port: u16,
    /// What each request sent, in order.
    requests: Arc<Mutex<Vec<Sent>>>,
    /// Whether a client took every ref that [`Access::ManyRefs`] adds.
    listed: Arc<AtomicBool>,
}

impl GitServer {
    /// Serves the repositories under `root` to those `access` lets fetch,
    /// with the certificate in `config`. The file `gitconfig` there, if any,
    /// configures the server's git.
    pub fn start(root: &Path, access: Access, config: Arc<ServerConfig>) -> GitServer {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let counted = requests.clone();
        let listed = Arc::new(AtomicBool::new(false));
        let sent = listed.clone();
        let root = root.to_path_buf();
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                let config = config.clone();
                let root = root.clone();
                let counted = counted.clone();
                let sent = sent.clone();
                thread::spawn(move || {
                    let connection = ServerConnection::new(config).unwrap();
                    let mut tls = StreamOwned::new(connection, stream);
                    let _ = serve(&mut tls, &root, access, &counted, &sent);
                });
            }
        });
        GitServer {
            port,
            requests,
            listed,
        }
    }

    /// The URL of the repository at `name` under the root.
    pub fn url(&self, name: &str) -> String {
        format!("https://localhost:{}/{name}", self.port)
    }

    /// Whether a client took every ref that [`Access::ManyRefs`] adds so far.
    pub fn listed(&self) -> bool {
        self.listed.load(Ordering::Relaxed)
    }

    pub fn requests(&self) -> usize {
        self.requests.lock().unwrap().len()
    }

    /// The `Authorization` header of each request so far, in order.
    pub fn authorizations(&self) -> Vec<Option<String>> {
        let requests = self.requests.lock().unwrap();
        requests.iter().map(|(sent, _)| sent.clone()).collect()
    }

    /// The body of each request so far that runs `command` of git's protocol
    /// version 2, such as `ls-refs`, in order.
    pub fn commands(&self, command: &str) -> Vec<String> {
        let requests = self.requests.lock().unwrap();
        let bodies = requests.iter().map(|(_, body)| body);
        (bodies.filter(|body| runs(body, command)))
            .map(|body| String::from_utf8_lossy(body).into_owned())
            .collect()
    }
}

/// Whether the request `body` runs `command` of git's protocol version 2.
fn runs(body: &[u8], command: &str) -> bool {
    let line = format!("command={command}");
    body.windows(line.len())
        .any(|found| found == line.as_bytes())
}

/// The length of each packet that [`write_refs`] writes: its own length in 4
/// hex digits, a commit in 40, and ` refs/changes/<8 digits>/1` and a newline.
const REF_LENGTH: usize = 69;

/// Writes `refs` refs, at most 100 million, that name `commit`, as a git
/// server lists them.
pub fn write_refs(out: &mut impl Write, commit: &str, refs: u32) -> io::Result<()> {
    for change in 0..refs {
        writeln!(out, "{REF_LENGTH:04x}{commit} refs/changes/{change:08}/1")?;
    }
    Ok(())
}

/// Answers each request on one connection, until the client closes it.
fn serve(
    stream: &mut (impl Read + Write),
    root: &Path,
    access: Access,
    requests: &Mutex<Vec<Sent>>,
    listed: &AtomicBool,
) -> io::Result<()> {
    let mut reader = BufReader::new(stream);
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            return Ok(());
        }
        let mut parts = line.split_whitespace();
        let method = parts.next().unwrap_or("").to_string();
        let target = parts.next().unwrap_or("").to_string();
        let mut headers = Vec::new();
        loop {
            let mut header = String::new();
            reader.read_line(&mut header)?;
            let header = header.trim_end().to_string();
            if header.is_empty() {
                break;
            }
            if let Some((name, value)) = header.split_once(':') {
                headers.push((name.trim().to_ascii_lowercase(), value.trim().to_string()));
            }
        }
        let header = |name: &str| {
            headers
                .iter()
                .find(|(found, _)| found == name)
                .map(|(_, value)| value.clone())
        };
        let mut body = Vec::new();
        if header("transfer-encoding").is_some_and(|value| value.contains("chunked")) {
            loop {
                let mut size = String::new();
                reader.read_line(&mut size)?;
                let size = usize::from_str_radix(size.trim(), 16).unwrap_or(0);
                let mut chunk = vec![0; size + 2];
                reader.read_exact(&mut chunk)?;
                if size == 0 {
                    break;
                }
                body.extend_from_slice(&chunk[..size]);
            }
        } else if let Some(length) = header("content-length") {
            let mut chunk = vec![0; length.parse().unwrap_or(0)];
            reader.read_exact(&mut chunk)?;
            body = chunk;
        }
        let sent = header("authorization");
        requests.lock().unwrap().push((sent.clone(), body.clone()));

        let refused = |head: String| (head, Vec::new());
        let unauthorized = |challenge: &str| {
            refused(format!(
                "HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: {challenge}\r\n"
            ))
        };
        let basic = "Basic realm=\"git\"";
        let mut more = 0;
        let (head, content) = match access {
            Access::Private => unauthorized(basic),
            Access::Kerberos => unauthorized("Negotiate"),
            Access::Password(signed_in) | Access::PackfileUris(signed_in)
                if sent.as_deref() != Some(signed_in) =>
            {
                unauthorized(basic)
            }
            Access::Forbidden => refused("HTTP/1.1 403 Forbidden\r\n".to_string()),
            Access::Redirect(port) => refused(format!(
                "HTTP/1.1 302 Found\r\nLocation: https://localhost:{port}{target}\r\n"
            )),
            Access::PackfileUris(..) => {
                // The arguments of git's `fetch` command come after the
                // packet `0001`.
                let at = runs(&body, "fetch")
                    .then(|| body.windows(4).position(|found| found == b"0001"))
                    .flatten();
                if let Some(at) = at {
                    body.splice(at + 4..at + 4, *b"0017packfile-uris https");
                }
                backend(root, &method, &target, &header, &body)?
            }
            Access::ManyRefs(refs) => {
                if runs(&body, "ls-refs") {
                    more = refs;
                }
                backend(root, &method, &target, &header, &body)?
            }
            Access::Public | Access::Password(..) => {
                backend(root, &method, &target, &header, &body)?
            }
        };
        let length = more as usize * REF_LENGTH + content.len();
        let mut out = BufWriter::with_capacity(64 << 10, reader.get_mut());
        write!(out, "{head}Content-Length: {length}\r\n\r\n")?;
        if more > 0 {
            // Each names the commit that the repository's first ref does,
            // which comes after the length of that ref's packet.
            let commit = String::from_utf8_lossy(&content[4..44]);
            write_refs(&mut out, &commit, more)?;
            out.flush()?;
            // The client can't be done before it has the content too, so a
            // test that waits for it always sees this.
            listed.store(true, Ordering::Relaxed);
        }
        out.write_all(&content)?;
        out.flush()?;
    }
}

/// What `git http-backend` answers: the head of an HTTP/1.1 response, without
/// the length of its content, and the content.
fn backend(
    root: &Path,
    method: &str,
    target: &str,
    header: &dyn Fn(&str) -> Option<String>,
    body: &[u8],
) -> io::Result<(String, Vec<u8>)> {
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let mut command = Command::new("git");
    command
        .arg("http-backend")
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("GIT_CONFIG_GLOBAL", root.join("gitconfig"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CEILING_DIRECTORIES", root.parent().unwrap_or(root))
        .current_dir(root)
        .env("GIT_PROJECT_ROOT", root)
        .env("GIT_HTTP_EXPORT_ALL", "1")
        .env("REQUEST_METHOD", method)
        .env("PATH_INFO", path)
        .env("QUERY_STRING", query)
        .env("REMOTE_ADDR", "127.0.0.1")
        .env("CONTENT_LENGTH", body.len().to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    for (name, variable) in [
        ("content-type", "CONTENT_TYPE"),
        ("content-encoding", "HTTP_CONTENT_ENCODING"),
        ("git-protocol", "GIT_PROTOCOL"),
    ] {
        if let Some(value) = header(name) {
            command.env(variable, value);
        }
    }
    let mut child = command.spawn()?;
    let mut stdin = child.stdin.take().unwrap();
    let body = body.to_vec();
    let writer = thread::spawn(move || stdin.write_all(&body));
    let output = child.wait_with_output()?;
    let _ = writer.join();
    let out = output.stdout;
    let split = out
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|at| (at, at + 4))
        .or_else(|| {
            out.windows(2)
                .position(|window| window == b"\n\n")
                .map(|at| (at, at + 2))
        })
        .unwrap_or((out.len(), out.len()));
    let head = String::from_utf8_lossy(&out[..split.0]);
    let content = &out[split.1..];
    let mut status = "200 OK".to_string();
    let mut reply = String::new();
    for line in head.lines() {
        match line.split_once(':') {
            Some((name, value)) if name.eq_ignore_ascii_case("status") => {
                status = value.trim().to_string();
            }
            Some(_) => {
                reply.push_str(line.trim_end());
                reply.push_str("\r\n");
            }
            None => {}
        }
    }
    Ok((format!("HTTP/1.1 {status}\r\n{reply}"), content.to_vec()))
}

/// An HTTPS proxy on loopback that takes every `CONNECT` to the tests' git
/// server, whatever host it names. With `https_proxy` set to it, `git`
/// fetches a source that only GitHub's forms can name, such as one with a
/// subdirectory, from that server. Its thread ends with the test process.
pub struct Proxy {
    pub port: u16,
    /// What each `CONNECT` asked for, such as `github.com:443`, in order.
    asked: Arc<Mutex<Vec<String>>>,
}

impl Proxy {
    /// A proxy to the git server on `port`.
    pub fn start(port: u16) -> Proxy {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let own = listener.local_addr().unwrap().port();
        let asked = Arc::new(Mutex::new(Vec::new()));
        let recorded = asked.clone();
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(client) = stream else { continue };
                let recorded = recorded.clone();
                thread::spawn(move || {
                    let _ = tunnel(client, port, &recorded);
                });
            }
        });
        Proxy { port: own, asked }
    }

    /// The value of `https_proxy` that sends `git` here.
    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    pub fn asked(&self) -> Vec<String> {
        self.asked.lock().unwrap().clone()
    }
}

/// Reads a `CONNECT` from `client`, and then copies bytes both ways between
/// it and the git server on `port`.
fn tunnel(client: std::net::TcpStream, port: u16, asked: &Mutex<Vec<String>>) -> io::Result<()> {
    let mut reader = BufReader::new(client.try_clone()?);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let mut parts = line.split_whitespace();
    if parts.next() != Some("CONNECT") {
        return Ok(());
    }
    asked
        .lock()
        .unwrap()
        .push(parts.next().unwrap_or("").to_string());
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header)? == 0 || header.trim_end().is_empty() {
            break;
        }
    }
    let server = std::net::TcpStream::connect(("127.0.0.1", port))?;
    let mut to_client = client.try_clone()?;
    to_client.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")?;
    let mut to_server = server.try_clone()?;
    let up = thread::spawn(move || {
        // What the client sent after its headers is already buffered.
        let _ = io::copy(&mut reader, &mut to_server);
        let _ = to_server.shutdown(std::net::Shutdown::Write);
    });
    let mut from_server = server;
    let _ = io::copy(&mut from_server, &mut to_client);
    let _ = to_client.shutdown(std::net::Shutdown::Write);
    let _ = up.join();
    Ok(())
}
