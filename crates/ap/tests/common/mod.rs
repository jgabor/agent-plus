//! What the tests that build an agent share. Each test crate uses only
//! some of it.

#![allow(dead_code, reason = "each test binary uses only some of this module")]

pub mod erofs;
pub mod fake_run;
pub mod git_server;
pub mod linted;
#[cfg(target_os = "linux")]
pub mod refused_call;
pub mod repo;
#[cfg(target_os = "linux")]
pub mod starts;

use std::collections::BTreeSet;
use std::ffi::CString;
use std::fs;
use std::io::{self, Read, Write};
use std::net::TcpListener;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt, symlink};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Output};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use agentfile::Os;
use ap::fetch::{Arch, Client};
use graviola::hashing::sha2::Sha256Context;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::{RootCertStore, ServerConfig, ServerConnection, StreamOwned};

/// Puts a stand-in for the pinned `OS minimal` layer in the store at `root`,
/// so that a build finds it and downloads nothing. It holds only the frame
/// that records a layer's zstd level, so a build that reads the layer, as a
/// boot does, fails. T1 builds with the real layer.
pub fn seed_os(root: &Path) {
    seed_layer(root, ap::fetch::os("minimal").sha256);
}

/// Puts a stand-in, as [`seed_os`] does, for each layer that `ap` pins for
/// any tier's OS image on this host.
pub fn seed_os_layers(root: &Path) {
    // The desktop tier's image holds every layer.
    for image in ap::lock::pinned(Os::Desktop) {
        seed_layer(root, image.own());
    }
}

/// Puts a stand-in, as [`seed_os`] does, for the layer with the digest
/// `sha256`.
pub fn seed_layer(root: &Path, sha256: &str) {
    let layers = root.join("zstd-layers");
    fs::create_dir_all(&layers).unwrap();
    // A zstd skippable frame of one byte, which holds level 3.
    let level_frame = [0x5a, 0x2a, 0x4d, 0x18, 1, 0, 0, 0, 3];
    fs::write(layers.join(sha256), level_frame).unwrap();
}

/// The Agentfile in SPEC.md's Example section, whose build context `dir`
/// gets the files that it names there. A host may lack
/// `/var/log/output.log`, so it shares `output.log`, beside `dir`, in its
/// place.
pub fn example(dir: &Path) -> String {
    let output = dir.with_file_name("output.log");
    fs::write(&output, "").unwrap();
    for path in ["references", "fixtures"] {
        fs::create_dir_all(dir.join(path)).unwrap();
    }
    fs::write(dir.join("fixtures/database.sqlite"), "rows").unwrap();
    let spec = include_str!("../../../../SPEC.md");
    let section = spec.split("\n## Example\n").nth(1).unwrap();
    let agentfile = section.split("\n````\n").nth(1).unwrap();
    let shared = "SHARE /var/log/output.log rw\n";
    assert_eq!(agentfile.matches(shared).count(), 1, "{agentfile}");
    let ours = format!("SHARE {} rw\n", output.display());
    format!("{}\n", agentfile.replace(shared, &ours))
}

/// The lockfile's line for the `OS minimal` layer in `guest/os/pin.toml`.
pub fn os_line() -> String {
    os_lines(Os::Minimal)
}

/// The lockfile's lines for the layers of the image of `os` in
/// `guest/os/pin.toml`.
pub fn os_lines(os: Os) -> String {
    (ap::lock::pinned(os).iter())
        .map(|image| format!("{image}\n"))
        .collect()
}

/// What a lockfile's line records for each architecture: `own` for this
/// host's, and `other` for the other one.
pub fn per_arch(own: &str, other: &str) -> String {
    let fields = Arch::ALL.map(|arch| match arch == Arch::HOST {
        true => format!("{} {own}", arch.name()),
        false => format!("{} {other}", arch.name()),
    });
    fields.join(" ")
}

/// The file the tests lock as their harness. A build only stores it, so any
/// bytes will do.
pub const HARNESS: &[u8] = b"#!/bin/sh\necho a harness\n";

/// The SHA-256 digest of `data`, in lowercase hex.
pub fn digest(data: &[u8]) -> String {
    let mut hash = Sha256Context::new();
    hash.update(data);
    hash.finish().iter().map(|b| format!("{b:02x}")).collect()
}

/// Where the download cache under `home` keeps the file with this digest.
pub fn cached(home: &Path, sha256: &str) -> PathBuf {
    home.join(".cache/ap").join(sha256)
}

/// The file Codex's release ships [`HARNESS`] in: one zstd frame.
pub fn codex_file() -> Vec<u8> {
    store::compress(HARNESS, 3)
}

/// The file a release of Antigravity or OpenCode ships [`HARNESS`] in: a
/// gzip-compressed tar archive holding `member`.
fn targz_file(member: &str) -> Vec<u8> {
    let mut tar = vec![0u8; 512];
    tar[..member.len()].copy_from_slice(member.as_bytes());
    tar[100..108].copy_from_slice(b"0000755\0");
    tar[108..116].copy_from_slice(b"0000000\0");
    tar[116..124].copy_from_slice(b"0000000\0");
    let size = format!("{:011o}\0", HARNESS.len());
    tar[124..136].copy_from_slice(size.as_bytes());
    tar[136..148].copy_from_slice(b"00000000000\0");
    tar[148..156].fill(b' ');
    tar[156] = b'0';
    tar[257..263].copy_from_slice(b"ustar\0");
    tar[263..265].copy_from_slice(b"00");
    let checksum: u32 = tar.iter().map(|&b| u32::from(b)).sum();
    tar[148..156].copy_from_slice(format!("{checksum:06o}\0 ").as_bytes());
    tar.extend_from_slice(HARNESS);
    let pad = (512 - (HARNESS.len() % 512)) % 512;
    tar.resize(tar.len() + pad + 1024, 0);

    let mut crc = !0u32;
    for &byte in &tar {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xEDB8_8320 & (0u32.wrapping_sub(crc & 1)));
        }
    }
    let crc = !crc;
    let compressed = miniz_oxide::deflate::compress_to_vec(&tar, 6);
    let mut gz = Vec::with_capacity(10 + compressed.len() + 8);
    gz.extend_from_slice(&[0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 3]);
    gz.extend_from_slice(&compressed);
    gz.extend_from_slice(&crc.to_le_bytes());
    gz.extend_from_slice(&(tar.len() as u32).to_le_bytes());
    gz
}

/// Puts the file for [`HARNESS`] in the download cache under `home`, and
/// writes the lockfile next to the Agentfile in `dir` that pins it, for the
/// harness the Agentfile names and the version it names, or `0.0.0` for a
/// channel, and the pinned `OS minimal` layer. Claude Code's file is
/// [`HARNESS`], Codex's is [`codex_file`], and Antigravity's and OpenCode's
/// are a [`targz_file`] that holds a file of the harness's name. The lockfile
/// records the file for both architectures, so a build asks for no other.
pub fn pin_harness(home: &Path, dir: &Path) {
    let source = fs::read_to_string(dir.join("Agentfile")).unwrap_or_default();
    let agent = source
        .lines()
        .find_map(|line| line.trim().strip_prefix("AGENT "))
        .unwrap_or("claude")
        .trim();
    let (harness, version) = agent.split_once(':').unwrap_or((agent, "latest"));
    let file = match harness {
        "codex" => codex_file(),
        "antigravity" | "opencode" => targz_file(harness),
        _ => HARNESS.to_vec(),
    };
    let sha256 = digest(&file);
    let path = cached(home, &sha256);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, file).unwrap();
    let version = match version.starts_with(|c: char| c.is_ascii_digit()) {
        true => version,
        false => "0.0.0",
    };
    // A Codex lock says its release publishes no code-mode host and no
    // bubblewrap.
    let files = match harness {
        "codex" => format!("{sha256} - -"),
        _ => sha256,
    };
    fs::write(
        dir.join("Agentfile.lock"),
        format!(
            "LOCK 1\nHARNESS {harness} {version} {}\n{}",
            per_arch(&files, &files),
            os_line(),
        ),
    )
    .unwrap();
}

/// The `HARNESS` record line in `lock`.
pub fn locked_harness(lock: &str) -> &str {
    lock.lines()
        .find(|line| line.starts_with("HARNESS "))
        .expect("lockfile has no HARNESS line")
}

// A self-signed certificate for `localhost` and `github.com`, valid until
// 2126. It's trusted only by the clients these tests build, so its key
// protects nothing. `github.com` lets a test reach its own server through a
// proxy, as a source that only GitHub's forms can name.
const CERT: &str = "-----BEGIN CERTIFICATE-----
MIIBfTCCASOgAwIBAgIUevk+zpA3P7/meoCIVgwj4T33hqAwCgYIKoZIzj0EAwIw
FDESMBAGA1UEAwwJbG9jYWxob3N0MCAXDTI2MTEzMDEwMzAxMFoYDzIxMjYxMTA2
MTAzMDEwWjAUMRIwEAYDVQQDDAlsb2NhbGhvc3QwWTATBgcqhkjOPQIBBggqhkjO
PQMBBwNCAARQZI1Prritf2bKkrPtRSlxmiyZaV+ikV449wERuUslN+j5vd7y1Jjo
wUMwodSwFhcHvOY5HYshJDoMDYxbTD36o1EwTzAdBgNVHQ4EFgQUg7uG341D27Z4
oFcvfmxGshf+ydwwIAYDVR0RBBkwF4IJbG9jYWxob3N0ggpnaXRodWIuY29tMAwG
A1UdEwEB/wQCMAAwCgYIKoZIzj0EAwIDSAAwRQIgbZTTXGeTjjP5ae9MtDfHBVYw
Cuk9PVpYbyzRENmK1dACIQD5oBI4ok4Hdlxgb28WD7RqMc0F0/To1N6YhkQ5mu/N
kA==
-----END CERTIFICATE-----
";
const KEY: &str = "-----BEGIN PRIVATE KEY-----
MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQg7KU1ClZJ9g1KkzE6
Vds97YyfjjvvgBhtOWImcdXndcuhRANCAARQZI1Prritf2bKkrPtRSlxmiyZaV+i
kV449wERuUslN+j5vd7y1JjowUMwodSwFhcHvOY5HYshJDoMDYxbTD36
-----END PRIVATE KEY-----
";

pub fn ok(body: &[u8]) -> Vec<u8> {
    let mut reply =
        format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len()).into_bytes();
    reply.extend_from_slice(body);
    reply
}

/// A reply that says it holds one byte more than `body`, so the download
/// ends early.
pub fn ends_early(body: &[u8]) -> Vec<u8> {
    let mut reply = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
        body.len() + 1
    )
    .into_bytes();
    reply.extend_from_slice(body);
    reply
}

/// A reply the server never sends. It resets the connection in its place.
pub const RESET: &[u8] = b"reset the connection";

pub fn redirect(location: &str) -> Vec<u8> {
    format!("HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\n\r\n").into_bytes()
}

/// An HTTPS server that answers each path with fixed bytes, and counts
/// requests. A path with more than one route gets them in turn, and then
/// the last again. Each connection has a thread of its own, and the threads
/// end with the test process.
pub struct Server {
    pub port: u16,
    pub requests: Arc<AtomicUsize>,
    pub paths: Arc<Mutex<Vec<String>>>,
    /// Whether the server answers the requests it reads.
    released: Arc<(Mutex<bool>, Condvar)>,
}

impl Server {
    /// `routes` receives the server's own origin, for writing redirects.
    pub fn start(routes: impl FnOnce(&str) -> Vec<(&'static str, Vec<u8>)>) -> Self {
        let server = Server::held(routes);
        server.release();
        server
    }

    /// A server that reads and counts each request, but answers none until
    /// [`Server::release`].
    pub fn held(routes: impl FnOnce(&str) -> Vec<(&'static str, Vec<u8>)>) -> Self {
        let config = tls_config();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let routes = Arc::new(routes(&format!("https://localhost:{port}")));
        let server = Server {
            port,
            requests: Arc::new(AtomicUsize::new(0)),
            paths: Arc::new(Mutex::new(Vec::new())),
            released: Arc::new((Mutex::new(false), Condvar::new())),
        };
        let (requests, paths) = (server.requests.clone(), server.paths.clone());
        let released = server.released.clone();
        thread::spawn(move || {
            for stream in listener.incoming() {
                let (config, routes) = (config.clone(), routes.clone());
                let (requests, paths) = (requests.clone(), paths.clone());
                let released = released.clone();
                thread::spawn(move || {
                    let connection = ServerConnection::new(config).unwrap();
                    let mut tls = StreamOwned::new(connection, stream.unwrap());
                    let Ok(head) = read_head(&mut tls) else {
                        return;
                    };
                    let path = head.split(' ').nth(1).unwrap().to_owned();
                    let earlier = {
                        let mut paths = paths.lock().unwrap();
                        paths.push(path.clone());
                        paths.iter().filter(|earlier| **earlier == path).count() - 1
                    };
                    requests.fetch_add(1, Ordering::SeqCst);
                    let (lock, changed) = &*released;
                    drop(changed.wait_while(lock.lock().unwrap(), |released| !*released));
                    let matching: Vec<_> =
                        routes.iter().filter(|(route, _)| *route == path).collect();
                    let reply = matching.get(earlier).or(matching.last());
                    let reply = reply.map_or(
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".as_slice(),
                        |(_, r)| r,
                    );
                    if reply == RESET {
                        reset(&tls.sock);
                        return;
                    }
                    let _ = tls.write_all(reply);
                    tls.conn.send_close_notify();
                    let _ = tls.flush();
                });
            }
        });
        server
    }

    /// Lets the server answer the requests it holds, and each one after.
    pub fn release(&self) {
        let (lock, changed) = &*self.released;
        *lock.lock().unwrap() = true;
        changed.notify_all();
    }

    pub fn url(&self, path: &str) -> String {
        format!("https://localhost:{}{path}", self.port)
    }

    pub fn requests(&self) -> usize {
        self.requests.load(Ordering::SeqCst)
    }
}

/// The configuration of a TLS server that presents the certificate for
/// `localhost` and `github.com`.
pub fn tls_config() -> Arc<ServerConfig> {
    let certs = vec![CertificateDer::from_pem_slice(CERT.as_bytes()).unwrap()];
    let key = PrivateKeyDer::from_pem_slice(KEY.as_bytes()).unwrap();
    Arc::new(
        ServerConfig::builder_with_provider(Arc::new(rustls_graviola::default_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(certs, key)
            .unwrap(),
    )
}

/// Writes the certificate that [`tls_config`] presents into `dir`, and
/// returns the file, for `GIT_SSL_CAINFO`.
pub fn certificate(dir: &Path) -> PathBuf {
    let file = dir.join("git-server.pem");
    fs::write(&file, CERT).unwrap();
    file
}

/// Makes closing `stream` reset it, as a dropped connection does.
fn reset(stream: &std::net::TcpStream) {
    use std::os::fd::AsRawFd;
    let linger = libc::linger {
        l_onoff: 1,
        l_linger: 0,
    };
    // SAFETY: the descriptor is open, and `linger` is a valid `SO_LINGER`
    // value that outlives the call.
    let set = unsafe {
        libc::setsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_LINGER,
            (&raw const linger).cast(),
            size_of::<libc::linger>() as libc::socklen_t,
        )
    };
    assert_eq!(set, 0, "{}", io::Error::last_os_error());
}

fn read_head(stream: &mut impl Read) -> io::Result<String> {
    let mut head = Vec::new();
    let mut byte = [0];
    while !head.ends_with(b"\r\n\r\n") {
        stream.read_exact(&mut byte)?;
        head.push(byte[0]);
    }
    Ok(String::from_utf8_lossy(&head).into_owned())
}

pub fn trusting_client() -> Client {
    let mut roots = RootCertStore::empty();
    roots
        .add(CertificateDer::from_pem_slice(CERT.as_bytes()).unwrap())
        .unwrap();
    Client::with_roots(roots)
}

/// What `ap` printed on standard output.
pub fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// What `ap` printed on standard error.
pub fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// Each command that `usage`, the usage message of `ap`, lists.
pub fn commands(usage: &str) -> BTreeSet<String> {
    (usage.lines())
        .filter_map(|line| line.trim_start_matches("usage:").trim().strip_prefix("ap "))
        .map(|line| line.split(' ').next().unwrap().to_owned())
        .collect()
}

/// Writes `prefix` to `path`, then extends it to `len` bytes as a sparse file.
pub fn sparse(path: &Path, prefix: &[u8], len: u64) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut file = fs::File::create(path).unwrap();
    file.write_all(prefix).unwrap();
    file.set_len(len).unwrap();
}

/// Creates a FIFO at `path`.
pub fn mkfifo(path: &Path) {
    let name = CString::new(path.as_os_str().as_bytes()).unwrap();
    // SAFETY: the name is a valid C string that outlives the call.
    let made = unsafe { libc::mkfifo(name.as_ptr(), 0o600) };
    assert_eq!(made, 0, "{}", io::Error::last_os_error());
}

/// Binds a Unix socket at `path`, however long the checkout's path is.
///
/// A socket address holds about 104 bytes, fewer than a deep checkout's
/// target directory needs, so this binds through a short link in `/tmp` to the
/// socket's directory, and removes the link afterwards.
pub fn bind(path: &Path) -> UnixListener {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let link = PathBuf::from(format!("/tmp/ap-bind-{}-{n}", std::process::id()));
    let _ = fs::remove_file(&link);
    symlink(path.parent().unwrap(), &link).unwrap();
    let socket = UnixListener::bind(link.join(path.file_name().unwrap()));
    fs::remove_file(&link).unwrap();
    socket.unwrap()
}

/// Opens the FIFO at `path` to write it, once a process has it open to read,
/// or gives `None` if `ended` is true first. `what` names the wait, as for
/// [`wait_until`].
///
/// Any process that reads the FIFO counts. On macOS, a process outside the
/// test can open a path just after a file is written there, so make the FIFO
/// at a path that held no file.
pub fn open_once_read(
    what: &str,
    path: &Path,
    mut ended: impl FnMut() -> bool,
) -> Option<fs::File> {
    let mut opened = None;
    wait_until(what, || {
        let mut options = fs::OpenOptions::new();
        options.write(true).custom_flags(libc::O_NONBLOCK);
        match options.open(path) {
            Ok(file) => opened = Some(file),
            Err(error) if error.raw_os_error() == Some(libc::ENXIO) => {}
            Err(error) => panic!("{error}"),
        }
        opened.is_some() || ended()
    });
    opened
}

/// Records a finished run of `agent` with two copy-on-write shares, of
/// directories it makes in `root`. The agent changed a file only in the
/// first, so an `ap apply` of the run has landed every change once it reads
/// the records of the second. Those are a FIFO, so it waits there until a
/// writer closes it. This returns the run's name and the FIFO.
pub fn run_that_waits_once_landed(
    runs: &store::Runs,
    root: &Path,
    agent: &str,
) -> (String, PathBuf) {
    let run = runs.create(agent, 1).unwrap().name;
    runs.create_pending(&run).unwrap();
    let [changed, unchanged] = ["changed", "unchanged"].map(|name| {
        let share = root.join(name);
        fs::create_dir(&share).unwrap();
        let pending = runs.create_pending_share(&run, &share).unwrap();
        fs::create_dir(pending.join("tree")).unwrap();
        pending
    });
    fs::write(changed.join("records"), "BASE \"made\" none\n").unwrap();
    repo::write(&changed, "made", 0o644, b"the agent's\n");
    let records = unchanged.join("records");
    mkfifo(&records);
    (run, records)
}

/// An `ap` the test started, killed if the test ends before it does.
pub struct Started(pub Option<Child>);

impl Started {
    pub fn id(&self) -> u32 {
        self.0.as_ref().unwrap().id()
    }

    pub fn exited(&mut self) -> bool {
        self.0.as_mut().unwrap().try_wait().unwrap().is_some()
    }

    pub fn output(mut self) -> Output {
        self.0.take().unwrap().wait_with_output().unwrap()
    }
}

impl Drop for Started {
    fn drop(&mut self) {
        if let Some(child) = &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Waits until `done` is true, and fails the test after a minute.
pub fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !done() {
        assert!(Instant::now() < deadline, "{what} took over a minute");
        #[expect(
            clippy::disallowed_methods,
            reason = "polls for the condition it waits for"
        )]
        thread::sleep(Duration::from_millis(10));
    }
}

/// Whether the process `pid` waits for a lock on a file, as `/proc/locks`
/// lists a waiter: `1: -> FLOCK  ADVISORY  WRITE <pid> <device>:<inode> ...`.
/// With `on`, only a wait for the file at that path counts, and none does
/// while the path names no file.
pub fn waits_for_a_lock(pid: u32, on: Option<&Path>) -> bool {
    use std::os::unix::fs::MetadataExt;
    let inode = match on.map(fs::metadata) {
        None => None,
        Some(Ok(file)) => Some(format!(":{}", file.ino())),
        Some(Err(error)) if error.kind() == io::ErrorKind::NotFound => return false,
        Some(Err(error)) => panic!("{error}"),
    };
    let locks = fs::read_to_string("/proc/locks").unwrap();
    let pid = pid.to_string();
    locks.lines().any(|line| {
        let fields: Vec<&str> = line.split_whitespace().collect();
        fields.get(1) == Some(&"->")
            && fields.get(5) == Some(&pid.as_str())
            && (inode.as_ref())
                .is_none_or(|inode| fields.get(6).is_some_and(|file| file.ends_with(inode)))
    })
}

/// Writes `data` at `path` beneath `dir`, even where that is too long to open
/// in one call.
pub fn write_deep(dir: &Path, path: &str, data: &[u8]) {
    let file = dir.join(".file");
    fs::write(&file, data).unwrap();
    move_deep(&file, dir, path);
}

/// Moves `from` to `path` beneath `dir`, even where that is too long to open
/// in one call. So each directory on the way is made around what it holds,
/// from the last one up.
fn move_deep(from: &Path, dir: &Path, path: &str) {
    let (inner, outer) = (dir.join(".inner"), dir.join(".outer"));
    fs::rename(from, &inner).unwrap();
    let (first, below) = path.split_once('/').unwrap();
    for name in below.rsplit('/') {
        fs::create_dir(&outer).unwrap();
        fs::rename(&inner, outer.join(name)).unwrap();
        fs::rename(&outer, &inner).unwrap();
    }
    fs::rename(&inner, dir.join(first)).unwrap();
}

/// Puts a directory of yours in `share`, at a path longer than `PATH_MAX`. It
/// holds `a.log`, and a `.gitignore` that names it. Returns the path of
/// `a.log`, and its `BASE` record, which `base` gives for a shorter path.
pub fn ignore_deep(share: &Path, base: impl Fn(&Path, &str) -> String) -> (String, String) {
    let mine = share.join("mine");
    fs::create_dir(&mine).unwrap();
    fs::write(mine.join(".gitignore"), "*.log\n").unwrap();
    fs::write(mine.join("a.log"), "mine\n").unwrap();
    let base = base(share, "mine/a.log");
    let deep = vec!["d".repeat(200); libc::PATH_MAX as usize / 200 + 1].join("/");
    move_deep(&mine, share, &deep);
    let log = format!("{deep}/a.log");
    let base = base.replace("mine/a.log", &log);
    (log, base)
}

/// Puts in the share's directory `pending` what an agent made that is too
/// long for your host: a file and a symlink that each have a path longer than
/// `PATH_MAX`, and `note`, a symlink whose target is the name returned, of 300
/// bytes. Also returns the lines that say why the first two are skipped.
pub fn write_too_long(pending: &Path) -> (String, String) {
    let target = "x".repeat(300);
    let tree = pending.join("tree");
    let mut records = fs::OpenOptions::new()
        .append(true)
        .open(pending.join("records"))
        .unwrap();
    let mut skipped = String::new();
    for (name, entry) in [("a", "FILE {} 644"), ("b", "SYMLINK {} \"main.rs\"")] {
        let dirs = vec![name.repeat(200); libc::PATH_MAX as usize / 200 + 1];
        for depth in 1..=dirs.len() {
            writeln!(records, "DIR \"{}\" 755", dirs[..depth].join("/")).unwrap();
        }
        let path = format!("{}/{name}", dirs.join("/"));
        write_deep(&tree, &path, b"");
        let entry = entry.replace("{}", &format!("\"{path}\""));
        writeln!(records, "{entry}").unwrap();
        skipped += &format!("skipped {path}: its path is too long\n");
    }
    fs::write(tree.join("note"), "").unwrap();
    writeln!(records, "SYMLINK \"note\" \"{target}\"").unwrap();
    (target, skipped)
}

/// Makes in `share` what [`close`] closes, before the agent starts.
pub fn open(share: &Path) {
    for dir in CLOSED.into_iter().chain(["data"]) {
        fs::create_dir_all(share.join(dir)).unwrap();
    }
    fs::write(share.join(".gitignore"), "cache/\npipe/\ntarget/\n").unwrap();
    fs::write(share.join("data/.gitignore"), "tmp\n").unwrap();
    for file in ["data/gone", "half/sub/old", "main.rs"] {
        fs::write(share.join(file), "one\n").unwrap();
        let mode = fs::Permissions::from_mode(0o644);
        fs::set_permissions(share.join(file), mode).unwrap();
    }
}

/// Records in the share's directory `pending` that the agent changed
/// `main.rs`, and something in each directory that [`open`] made. It replaced
/// `half` with a directory that holds a `sub` too, and `pipe` with a fifo.
/// Then gives each of those that it removed or replaced `mode`, but only `sub`
/// of `half`, and `data`, which it didn't, a mode that lets you do nothing.
/// You added a file to two of them first. `base` is the record of your file at
/// a path. [`reopen`] lets you into all of them again.
pub fn close(share: &Path, pending: &Path, base: fn(&Path, &str) -> String, mode: u32) {
    let mut records = String::new();
    for path in [
        "cache",
        "conf",
        "data/gone",
        "fresh",
        "old/pgdata",
        "old",
        "pgdata",
        "pipe",
    ] {
        records += &format!("{}\nDELETE \"{path}\"\n", base(share, path));
    }
    for path in ["half", "half/sub", "half/sub/old", "main.rs"] {
        records += &format!("{}\n", base(share, path));
    }
    records += "DIR \"fresh\" 755 opaque\nSYMLINK \"fresh/link\" \"f\"\n";
    records += "BASE \"data/target\" none\nDIR \"data/target\" 755 opaque\n";
    records += "DIR \"half\" 755 opaque\nDIR \"half/sub\" 755\nFIFO \"pipe\" 644\n";
    let tree = pending.join("tree");
    for (path, text) in [
        ("conf", "conf\n"),
        ("data/sub/.git/config", "[core]\n"),
        ("data/tmp", "tmp\n"),
        ("data/x", "x\n"),
        ("fresh/f", "f\n"),
        ("half/sub/g", "g\n"),
        ("main.rs", "two\n"),
    ] {
        fs::create_dir_all(tree.join(path).parent().unwrap()).unwrap();
        fs::write(tree.join(path), text).unwrap();
        records += &format!("BASE \"{path}\" none\nFILE \"{path}\" 644\n");
    }
    let mut file = fs::OpenOptions::new()
        .append(true)
        .open(pending.join("records"))
        .unwrap();
    file.write_all(records.as_bytes()).unwrap();
    for file in ["fresh/z", "pgdata/y"] {
        fs::write(share.join(file), "yours\n").unwrap();
    }
    for dir in CLOSED {
        // The time of the change below could be the one that `base` has.
        let yours = fs::File::open(share.join(dir)).unwrap();
        yours.set_modified(std::time::UNIX_EPOCH).unwrap();
        fs::set_permissions(share.join(dir), fs::Permissions::from_mode(mode)).unwrap();
    }
    fs::set_permissions(share.join("data"), fs::Permissions::from_mode(0o000)).unwrap();
}

/// Each directory that [`close`] gives a mode you choose.
const CLOSED: [&str; 7] = [
    "cache",
    "conf",
    "fresh",
    "half/sub",
    "old/pgdata",
    "pgdata",
    "pipe",
];

pub fn reopen(share: &Path) {
    for dir in CLOSED.into_iter().chain(["data"]) {
        fs::set_permissions(share.join(dir), fs::Permissions::from_mode(0o755)).unwrap();
    }
}
