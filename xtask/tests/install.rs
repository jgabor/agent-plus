//! Runs the `install.sh` of a release that `dist` built, against a server here
//! in place of GitHub's.
//!
//! Its tests read the whole tree, because they run `xtask`, cargo, and git
//! on checkouts of their own in it.

use checkout::{Checkout, INSTALLER, NAME, stderr, stdout};
use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, LazyLock, Mutex};
use std::thread;

#[path = "common/dist.rs"]
mod checkout;
mod common;

/// Where the script finds a release, which a test puts its server in place of.
const RELEASES: &str = "https://github.com/jgabor/agent-plus/releases";
/// Every program that the script may start on this host. GNU tar starts `gzip`.
#[cfg(not(target_os = "macos"))]
const TOOLS: &[&str] = &[
    "chmod",
    "curl",
    "gzip",
    "mkdir",
    "mktemp",
    "mv",
    "rm",
    "sh",
    "sha256sum",
    "tar",
    "uname",
];
#[cfg(target_os = "macos")]
const TOOLS: &[&str] = &[
    "chmod", "curl", "gzip", "mkdir", "mktemp", "mv", "rm", "sh", "shasum", "sw_vers", "sysctl",
    "tar", "uname",
];
const OLD: &str = "#!/bin/sh\necho old\n";
/// A `sysctl` on a Mac with Apple Silicon, which says so under Rosetta too.
const APPLE_SILICON: &str = "[ \"$*\" = '-n hw.optional.arm64' ] && echo 1";
/// One on a Mac with an Intel processor, which doesn't know the name.
const INTEL: &str = "echo \"sysctl: unknown oid '$2'\" >&2; exit 1";
/// What the script says to add to the shell's startup file.
const ADD: &str = "export PATH=\"$HOME/.local/bin:$PATH\"\n";

/// The archive and the installer of a candidate that `dist` builds once for
/// all the tests.
static RELEASE: LazyLock<(Vec<u8>, String)> = LazyLock::new(|| {
    let checkout = Checkout::new("install", &[]);
    let output = checkout.dist(&["v0.2.0-rc.1"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let archive = fs::read(checkout.wrote(&format!("{NAME}.tar.gz"))).unwrap();
    (archive, checkout.installer())
});

/// A server that gives one answer to every request, and the paths asked for.
struct Server {
    url: String,
    asked: Arc<Mutex<Vec<String>>>,
}

impl Server {
    fn new(answer: Vec<u8>) -> Server {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let asked = Arc::new(Mutex::new(Vec::new()));
        let paths = Arc::clone(&asked);
        thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut lines = BufReader::new(stream.try_clone().unwrap()).lines();
                let request = lines.next().unwrap().unwrap();
                // The headers end at an empty line.
                while lines.next().is_some_and(|line| !line.unwrap().is_empty()) {}
                let path = request.split(' ').nth(1).unwrap().to_string();
                paths.lock().unwrap().push(path);
                // The other side can hang up first.
                let _ = stream.write_all(&answer);
            }
        });
        Server { url, asked }
    }

    /// One that says `length` bytes come, and sends `body`.
    fn sending(body: &[u8], length: usize) -> Server {
        let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {length}\r\n\r\n");
        Server::new([head.as_bytes(), body].concat())
    }

    fn asked(&self) -> Vec<String> {
        self.asked.lock().unwrap().clone()
    }
}

/// A user with a new `HOME`, and a `PATH` that holds only `TOOLS`.
struct User(PathBuf);

impl User {
    fn new(name: &str) -> User {
        let root = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join("install")
            .join(name);
        if root.exists() {
            fs::remove_dir_all(&root).unwrap();
        }
        for directory in ["home", "tmp", "tools"] {
            fs::create_dir_all(root.join(directory)).unwrap();
        }
        let user = User(root);
        let path = env::var_os("PATH").unwrap();
        for tool in TOOLS {
            let found = env::split_paths(&path)
                .map(|directory| directory.join(tool))
                .find(|file| file.is_file())
                .unwrap_or_else(|| panic!("{tool} isn't on PATH"));
            symlink(found, user.tool(tool)).unwrap();
        }
        user
    }

    /// One who has an older `ap`.
    fn with_ap(name: &str) -> User {
        let user = User::new(name);
        fs::create_dir_all(user.bin()).unwrap();
        common::write_tool(&user.bin().join("ap"), OLD);
        user
    }

    fn bin(&self) -> PathBuf {
        self.0.join("home/.local/bin")
    }

    fn tool(&self, name: &str) -> PathBuf {
        self.0.join("tools").join(name)
    }

    /// Puts a script in place of the tool `name`.
    fn fake(&self, name: &str, script: &str) {
        let _ = fs::remove_file(self.tool(name));
        common::write_tool(&self.tool(name), &format!("#!/bin/sh\n{script}\n"));
    }

    /// Pipes `script` into `sh`, with `server` in place of GitHub, and
    /// `path` before the tools on `PATH`.
    fn pipes(&self, script: &str, server: &Server, path: &[PathBuf]) -> Output {
        let script = script.replace(RELEASES, &server.url);
        let path = env::join_paths(path.iter().chain([&self.0.join("tools")])).unwrap();
        let mut child = Command::new(self.tool("sh"))
            .env_clear()
            .env("HOME", self.0.join("home"))
            .env("TMPDIR", self.0.join("tmp"))
            .env("PATH", path)
            .current_dir(&self.0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut input = child.stdin.take().unwrap();
        input.write_all(script.as_bytes()).unwrap();
        drop(input);
        child.wait_with_output().unwrap()
    }

    /// Every file in `HOME`, by its path there, and what it holds.
    fn files(&self) -> BTreeMap<PathBuf, Vec<u8>> {
        let mut files = BTreeMap::new();
        let home = self.0.join("home");
        let mut directories = vec![home.clone()];
        while let Some(directory) = directories.pop() {
            for entry in fs::read_dir(directory).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    directories.push(path);
                } else {
                    let name = path.strip_prefix(&home).unwrap().to_path_buf();
                    files.insert(name, fs::read(&path).unwrap());
                }
            }
        }
        files
    }

    /// The script put the release's `ap` in place, and left nothing else.
    #[track_caller]
    fn assert_installed(&self, output: &Output) {
        assert_eq!(output.status.code(), Some(0), "{}", stderr(output));
        assert_eq!(stderr(output), "");
        let ap = self.bin().join("ap");
        let mode = fs::metadata(&ap).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o755);
        assert_eq!(stdout(&Command::new(&ap).output().unwrap()), "noted\n");
        let files: Vec<PathBuf> = self.files().into_keys().collect();
        assert_eq!(files, [Path::new(".local/bin/ap")]);
        self.assert_no_work();
    }

    /// The script failed, saying `why`.
    #[track_caller]
    fn assert_refused(&self, output: &Output, why: &str) {
        assert_ne!(output.status.code(), Some(0), "{}", stdout(output));
        assert!(stderr(output).contains(why), "{}", stderr(output));
        self.assert_kept();
    }

    /// The older `ap` is still there, and nothing else is.
    #[track_caller]
    fn assert_kept(&self) {
        let old = (PathBuf::from(".local/bin/ap"), OLD.as_bytes().to_vec());
        assert!(self.files() == BTreeMap::from([old]), "HOME changed");
        self.assert_no_work();
    }

    #[track_caller]
    fn assert_no_work(&self) {
        assert_eq!(fs::read_dir(self.0.join("tmp")).unwrap().count(), 0);
    }
}

#[test]
fn it_installs_its_own_releases_ap_in_a_new_home() {
    let (archive, script) = &*RELEASE;
    let server = Server::sending(archive, archive.len());
    let user = User::new("new");
    let output = user.pipes(script, &server, &[]);
    user.assert_installed(&output);
    assert_eq!(
        server.asked(),
        [format!("/download/v0.2.0-rc.1/{NAME}.tar.gz")]
    );
    let said = stdout(&output);
    let bin = user.bin().display().to_string();
    for part in [
        &format!("Installed ap 0.2.0 in {bin}/ap\n"),
        &format!("{bin} isn't on your PATH"),
        ADD,
    ] {
        assert!(said.contains(part), "{said}");
    }

    // The line that it says to add finds `ap`.
    let found = Command::new("sh")
        .args(["-c", &format!("{ADD}command -v ap")])
        .env("HOME", user.0.join("home"))
        .output()
        .unwrap();
    assert_eq!(stdout(&found), format!("{bin}/ap\n"));
}

#[test]
fn it_replaces_an_older_ap_that_path_already_finds() {
    let (archive, script) = &*RELEASE;
    let server = Server::sending(archive, archive.len());
    let user = User::with_ap("older");
    #[cfg(not(target_os = "macos"))]
    {
        // A Mac can have `shasum` alone.
        let sha256sum = fs::canonicalize(user.tool("sha256sum")).unwrap();
        fs::remove_file(user.tool("sha256sum")).unwrap();
        symlink(sha256sum, user.0.join("sha256sum")).unwrap();
        user.fake("shasum", "[ \"$*\" = '-a 256' ] && exec ./sha256sum");
    }
    let output = user.pipes(script, &server, &[user.bin()]);
    user.assert_installed(&output);
    assert!(!stdout(&output).contains("PATH"), "{}", stdout(&output));
}

#[test]
fn a_shell_under_rosetta_installs_the_archive_for_apple_silicon() {
    let (archive, script) = &*RELEASE;
    let user = User::new("rosetta");
    let mac = "ap-0.2.0-aarch64-apple-darwin";
    #[cfg(target_os = "macos")]
    let (archive, script) = (archive.clone(), script.clone());
    #[cfg(not(target_os = "macos"))]
    let (archive, script) = {
        // `dist` on Linux builds only Linux's archive, so this one is Linux's, renamed.
        fs::write(user.0.join("linux.tar.gz"), archive).unwrap();
        let renames = format!(
            "tar -xzf linux.tar.gz; mv {NAME} {mac}; tar -czf mac.tar.gz {mac}; sha256sum mac.tar.gz"
        );
        let renamed = Command::new("sh")
            .args(["-ec", &renames])
            .current_dir(&user.0)
            .output()
            .unwrap();
        assert!(renamed.status.success(), "{}", stderr(&renamed));
        let said = stdout(&renamed);
        let digest = said.split(' ').next().unwrap();
        let script = script.replace("\nmacos=\n", &format!("\nmacos={digest}\n"));
        let archive = fs::read(user.0.join("mac.tar.gz")).unwrap();
        (archive, script)
    };
    let server = Server::sending(&archive, archive.len());

    user.fake("uname", "echo Darwin x86_64");
    user.fake("sw_vers", "echo 15.1");
    user.fake("sysctl", APPLE_SILICON);
    let output = user.pipes(&script, &server, &[]);
    user.assert_installed(&output);
    assert_eq!(
        server.asked(),
        [format!("/download/v0.2.0-rc.1/{mac}.tar.gz")]
    );
}

#[test]
fn a_bad_download_leaves_the_ap_you_had() {
    let (archive, script) = &*RELEASE;
    let half = &archive[..archive.len() / 2];
    let mut other = archive.clone();
    *other.last_mut().unwrap() ^= 1;
    // A server that gives no length can only hang up at the end.
    let unsaid = [&b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n"[..], half].concat();
    let missing = b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".to_vec();
    let digest = "nothing was installed, because the archive's SHA-256 is ";
    let download = "nothing was installed, because the download failed";
    let cases = [
        ("other", Server::sending(&other, other.len()), digest),
        ("half", Server::sending(half, archive.len()), download),
        ("unsaid", Server::new(unsaid), digest),
        ("missing", Server::new(missing), download),
    ];
    common::each(&cases, |(name, server, why)| {
        let user = User::with_ap(name);
        let output = user.pipes(script, server, &[]);
        user.assert_refused(&output, why);
        assert!(!server.asked().is_empty(), "{name}");
    });
}

#[test]
fn an_archive_that_unpacks_in_part_leaves_the_ap_you_had() {
    let (archive, script) = &*RELEASE;
    let server = Server::sending(archive, archive.len());
    let user = User::with_ap("part");
    user.fake("tar", "echo half; echo 'no space' >&2; exit 1");
    let output = user.pipes(script, &server, &[]);
    user.assert_refused(&output, "no space");
}

#[test]
fn a_directory_in_the_place_of_ap_is_refused() {
    let (archive, script) = &*RELEASE;
    let server = Server::sending(archive, archive.len());
    let user = User::new("directory");
    fs::create_dir_all(user.bin().join("ap")).unwrap();
    let output = user.pipes(script, &server, &[]);
    assert_eq!(output.status.code(), Some(1), "{}", stdout(&output));
    let why = "ap is a directory";
    assert!(stderr(&output).contains(why), "{}", stderr(&output));
    assert_eq!(server.asked(), [""; 0]);
    assert!(user.files().is_empty());
    user.assert_no_work();
}

#[test]
fn a_script_that_ends_early_installs_nothing() {
    let (archive, script) = &*RELEASE;
    let server = Server::sending(archive, archive.len());
    let user = User::with_ap("early");
    // Each line's end, but the last line's.
    for (end, _) in script.trim_end().match_indices('\n') {
        user.pipes(&script[..=end], &server, &[]);
        user.assert_kept();
    }
    assert_eq!(server.asked(), [""; 0]);
}

#[test]
fn a_host_with_no_archive_is_refused_with_the_hosts_that_have_one() {
    let (_, script) = &*RELEASE;
    let server = Server::new(Vec::new());
    let hosts = "`ap` runs on Linux x86_64, and on macOS 15 or newer on Apple Silicon";
    let user = User::with_ap("hosts");
    for (host, macos, sysctl, why) in [
        ("Linux aarch64", "", INTEL, hosts),
        ("FreeBSD amd64", "", INTEL, hosts),
        ("Darwin x86_64", "15.1", INTEL, hosts),
        // A shell under Rosetta.
        (
            "Darwin x86_64",
            "14.7.2",
            APPLE_SILICON,
            "and this is Darwin arm64 14.7.2",
        ),
        ("Darwin arm64", "14.7.2", APPLE_SILICON, hosts),
        // This build leaves the other host's digest empty.
        #[cfg(not(target_os = "macos"))]
        (
            "Darwin arm64",
            "15.1",
            APPLE_SILICON,
            "no archive for aarch64-apple-darwin",
        ),
        #[cfg(not(target_os = "macos"))]
        (
            "Darwin arm64",
            "26.0",
            APPLE_SILICON,
            "no archive for aarch64-apple-darwin",
        ),
        #[cfg(target_os = "macos")]
        (
            "Linux x86_64",
            "",
            INTEL,
            "no archive for x86_64-unknown-linux-musl",
        ),
    ] {
        user.fake("uname", &format!("echo {host}"));
        user.fake("sw_vers", &format!("echo {macos}"));
        user.fake("sysctl", sysctl);
        let output = user.pipes(script, &server, &[]);
        user.assert_refused(&output, why);
    }
    assert_eq!(server.asked(), [""; 0]);
}

#[test]
fn the_script_in_the_repository_is_of_no_release() {
    let user = User::with_ap("template");
    let server = Server::new(Vec::new());
    let output = user.pipes(INSTALLER, &server, &[]);
    #[cfg(target_os = "macos")]
    let expected = "no archive for aarch64-apple-darwin";
    #[cfg(not(target_os = "macos"))]
    let expected = "no archive for x86_64-unknown-linux-musl";
    user.assert_refused(&output, expected);
    assert_eq!(server.asked(), [""; 0]);
}
