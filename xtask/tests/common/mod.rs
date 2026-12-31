//! What the test binaries share.

use std::collections::{HashMap, HashSet};
use std::env;
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{Read, Write};
#[cfg(target_os = "linux")]
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

/// How long a test waits for what it expects before it fails. A run that is
/// slow to get there only makes it wait longer.
#[allow(dead_code, reason = "each test binary uses only some of this module")]
pub const LIMIT: Duration = Duration::from_secs(120);

/// Writes an executable that a test can run at once. A child process does the
/// writing. If this process held the file open for writing, a `fork` on another
/// thread could copy that descriptor, and until that child reached `exec`,
/// running the file would fail with `Text file busy`.
#[allow(dead_code, reason = "each test binary uses only some of this module")]
pub fn write_tool(path: &Path, content: &str) {
    let mut child = Command::new("sh")
        .args(["-c", "cat > \"$1\" && chmod 755 \"$1\"", "sh"])
        .arg(path)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    input.write_all(content.as_bytes()).unwrap();
    drop(input);
    assert!(child.wait().unwrap().success(), "{}", path.display());
}

/// The caller's toolchain, found where rustup would find it, for a test that
/// gives its command a `HOME` of its own.
#[allow(dead_code, reason = "each test binary uses only some of this module")]
pub fn rustup_home() -> PathBuf {
    std::env::var_os("RUSTUP_HOME").map_or_else(
        || PathBuf::from(std::env::var_os("HOME").expect("HOME is set")).join(".rustup"),
        PathBuf::from,
    )
}

/// The XDG base directories, which default to places in `HOME`, and which a
/// caller can name for itself.
#[allow(dead_code, reason = "each test binary uses only some of this module")]
pub const XDG: [&str; 4] = [
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_CACHE_HOME",
    "XDG_STATE_HOME",
];

/// The environment of a caller whose home is `home`, with each XDG directory
/// in it.
#[allow(dead_code, reason = "each test binary uses only some of this module")]
pub fn caller(home: &Path) -> Vec<(&'static str, String)> {
    let mut env = vec![("HOME", home.display().to_string())];
    env.extend(XDG.map(|name| (name, home.join(name).display().to_string())));
    env
}

/// Checks `seen`, the environment of a command that xtask started, one
/// `NAME=value` a line. Its `HOME` is a directory in `target`, cargo and
/// rustup have the homes `cargo` and `rustup`, and no XDG directory is set.
#[allow(dead_code, reason = "each test binary uses only some of this module")]
pub fn assert_scratch_home(seen: &str, target: &Path, cargo: &Path, rustup: &Path) {
    let seen: std::collections::HashMap<&str, &str> = seen
        .lines()
        .filter_map(|line| line.split_once('='))
        .collect();
    let home = Path::new(seen.get("HOME").expect("HOME is set"));
    assert!(
        home.starts_with(target) && home.is_dir(),
        "HOME is {}, not a directory in {}",
        home.display(),
        target.display()
    );
    assert_eq!(seen.get("CARGO_HOME").map(Path::new), Some(cargo));
    assert_eq!(seen.get("RUSTUP_HOME").map(Path::new), Some(rustup));
    for name in XDG {
        assert_eq!(seen.get(name), None, "{name} is set");
    }
}

/// A cargo home for each cargo a test starts that resolves dependencies,
/// itself or through xtask. Such a cargo takes the package-cache lock in its
/// home, and in the owner's `~/.cargo` a download or a cache cleanup can hold
/// that lock for many seconds. The fixtures fetch no crate from a registry,
/// only local git and path dependencies, so a home of their own serves.
#[allow(dead_code, reason = "each test binary uses only some of this module")]
pub fn cargo_home() -> PathBuf {
    Path::new(env!("CARGO_TARGET_TMPDIR")).join("cargo-home")
}

/// The directory of the `cargo` that runs these tests, which holds its `rustc`
/// too. A fixture that finds them here skips rustup's proxy, which would
/// otherwise start before every `cargo` and `rustc` the fixture runs.
#[allow(dead_code, reason = "each test binary uses only some of this module")]
pub fn toolchain() -> PathBuf {
    let cargo = env::var_os("CARGO").expect("cargo runs these tests");
    Path::new(&cargo)
        .parent()
        .expect("cargo is in a directory")
        .to_path_buf()
}

/// A `PATH` that searches `first`, then the toolchain, then the caller's own.
#[allow(dead_code, reason = "each test binary uses only some of this module")]
pub fn path(first: &[&Path]) -> OsString {
    let toolchain = toolchain();
    let rest = env::var_os("PATH").expect("PATH is set");
    let dirs = first
        .iter()
        .map(|dir| dir.to_path_buf())
        .chain([toolchain])
        .chain(env::split_paths(&rest));
    env::join_paths(dirs).expect("no directory on PATH holds a colon")
}

/// Runs `case` on every item at once, each on a thread of its own, and
/// panics after all of them finish if any one did.
#[allow(dead_code, reason = "each test binary uses only some of this module")]
pub fn each<T: Sync>(items: &[T], case: impl Fn(&T) + Sync) {
    thread::scope(|scope| {
        for item in items {
            let case = &case;
            scope.spawn(move || case(item));
        }
    });
}

/// Makes a FIFO, where a test and what it runs can wait for each other.
#[allow(dead_code, reason = "each test binary uses only some of this module")]
pub fn fifo(path: &Path) {
    let made = Command::new("mkfifo").arg(path).status().unwrap();
    assert!(made.success(), "{}", path.display());
}

/// Opens both ends of a FIFO, without waiting for another side. While the file
/// it returns is open, neither side waits for the other to come, and a byte
/// that one writes stays until the other reads it.
#[allow(dead_code, reason = "each test binary uses only some of this module")]
pub fn keep_open(path: &Path) -> File {
    OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .unwrap()
}

/// Opens a FIFO, which waits for the other side to open it too, so neither
/// side needs a sleep. A writer writes a newline, which a shell's `read`
/// also takes, and a reader reads that one byte. It doesn't wait for the
/// writer to close, because macOS can lose that end when the writer comes and
/// goes while the reader opens. Fails the test if the other side never comes.
#[allow(dead_code, reason = "each test binary uses only some of this module")]
pub fn meet(path: &Path, write: bool) {
    let path = path.to_path_buf();
    let (met, done) = mpsc::channel();
    thread::spawn(move || {
        if write {
            fs::write(&path, "\n").unwrap();
        } else {
            let mut byte = [0];
            File::open(&path).unwrap().read_exact(&mut byte).unwrap();
        }
        let _ = met.send(());
    });
    assert!(
        done.recv_timeout(LIMIT).is_ok(),
        "nothing met this test at the FIFO"
    );
}

/// Holds the lock `name` in the lock directory of the repository at `root`,
/// as another run of xtask would, until the file it returns is dropped.
#[allow(dead_code, reason = "each test binary uses only some of this module")]
pub fn hold(root: &Path, name: &str) -> fs::File {
    let directory = root.join(".git/xtask");
    fs::create_dir_all(&directory).unwrap();
    let held = fs::File::create(directory.join(name)).unwrap();
    held.lock().unwrap();
    held
}

/// Whether something holds a lock on the file at `path`, shared or alone. A
/// child that another thread starts can keep a copy of the file open for a
/// moment, so this unlocks it, and doesn't leave that to the close.
#[allow(dead_code, reason = "each test binary uses only some of this module")]
pub fn locked(path: &Path) -> bool {
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .unwrap();
    match file.try_lock() {
        Ok(()) => {
            file.unlock().unwrap();
            false
        }
        Err(TryLockError::WouldBlock) => true,
        Err(TryLockError::Error(e)) => panic!("{}: {e}", path.display()),
    }
}

/// Whether a process waits for the lock that this one holds on the file at
/// `path`. The kernel then keeps it there until this process lets the lock go.
/// Only Linux lists the requests that wait, in `/proc/locks`, each below the
/// lock it waits for and with its number. The holder counts too, because btrfs
/// lists each of its subvolumes under one device, and subvolumes reuse inode
/// numbers.
#[cfg(target_os = "linux")]
#[allow(dead_code, reason = "each test binary uses only some of this module")]
pub fn waited_for(path: &Path) -> bool {
    let inode = format!(":{}", fs::metadata(path).unwrap().ino());
    let holder = std::process::id().to_string();
    let locks = fs::read_to_string("/proc/locks").unwrap();
    let mut held = None;
    locks.lines().any(|line| {
        let words: Vec<&str> = line.split_whitespace().collect();
        match words[..] {
            [number, "->", "FLOCK", _, _, _, file, ..] => held == Some((number, file)),
            [number, "FLOCK", _, _, by, file, ..] if by == holder && file.ends_with(&inode) => {
                held = Some((number, file));
                false
            }
            _ => false,
        }
    })
}

/// Returns once a process waits for the lock that this one holds on the file at
/// `path`, as `waited_for` says.
#[cfg(target_os = "linux")]
#[allow(dead_code, reason = "each test binary uses only some of this module")]
pub fn wait_for_a_waiter(path: &Path) {
    let why = format!("nothing waited for the lock on {}", path.display());
    wait_until(&why, || waited_for(path));
}

/// Returns once `ready` is true, or fails the test with `why` at the limit.
#[allow(dead_code, reason = "each test binary uses only some of this module")]
pub fn wait_until(why: &str, mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + LIMIT;
    while !ready() {
        assert!(Instant::now() < deadline, "{why}");
        #[expect(
            clippy::disallowed_methods,
            reason = "polls for the condition it waits for"
        )]
        thread::sleep(Duration::from_millis(20));
    }
}

/// The state of process `pid`, as `/proc` gives it, such as `T` for one held
/// still.
#[cfg(target_os = "linux")]
#[allow(dead_code, reason = "each test binary uses only some of this module")]
pub fn state(pid: &str) -> String {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    let (_, after) = stat.rsplit_once(')').unwrap();
    after.split_whitespace().next().unwrap().to_string()
}

/// Whether process `pid` runs, as `ps` says on Linux and macOS alike.
#[allow(dead_code, reason = "each test binary uses only some of this module")]
pub fn running(pid: &str) -> bool {
    ps_stat(pid).is_some_and(|stat| alive(&stat))
}

/// The state of process `pid` as `ps` reads it, such as `Ss`, or `None` when
/// the process is gone. `ps` exits 1 and says nothing when it is gone, and
/// says why when it can't look.
#[allow(dead_code, reason = "each test binary uses only some of this module")]
pub fn ps_stat(pid: &str) -> Option<String> {
    let ps = Command::new("ps")
        .args(["-o", "stat=", "-p", pid])
        .output()
        .unwrap();
    if !ps.status.success() {
        let said = String::from_utf8_lossy(&ps.stderr);
        assert!(
            ps.status.code() == Some(1) && said.is_empty(),
            "`ps` couldn't look for process {pid:?}, {}: {said}",
            ps.status
        );
        return None;
    }
    Some(String::from_utf8_lossy(&ps.stdout).into_owned())
}

/// Whether a process whose state `ps` reads as `stat` hasn't exited. One
/// that has is a zombie, `Z`, until it is reaped, and on Linux then dead,
/// `X`, until the kernel releases it.
#[allow(dead_code, reason = "each test binary uses only some of this module")]
pub fn alive(stat: &str) -> bool {
    !stat.trim_start().starts_with(['Z', 'X'])
}

/// Live, non-zombie processes as `(pid, ppid, sid)`.
#[allow(dead_code, reason = "each test binary uses only some of this module")]
pub fn live_processes() -> Vec<(u32, u32, u32)> {
    fs::read_dir("/proc")
        .unwrap()
        .filter_map(|entry| {
            let pid = entry.ok()?.file_name().into_string().ok()?.parse().ok()?;
            let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
            // After the name: the state, the parent, the group, and the
            // session.
            let (_, rest) = stat.rsplit_once(')')?;
            let fields: Vec<&str> = rest.split_whitespace().collect();
            if fields.first() == Some(&"Z") {
                return None;
            }
            let ppid = fields.get(1)?.parse().ok()?;
            let sid = fields.get(3)?.parse().ok()?;
            Some((pid, ppid, sid))
        })
        .collect()
}

/// Kills `root` and every process that descends from it by parent, and again
/// until none is left, as Claude Code stops a background command by walking
/// its process tree.
#[allow(dead_code, reason = "each test binary uses only some of this module")]
pub fn stop_tree(root: u32) {
    loop {
        let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
        let mut alive = HashSet::new();
        for (pid, ppid, _) in live_processes() {
            alive.insert(pid);
            children.entry(ppid).or_default().push(pid);
        }
        let mut tree = Vec::new();
        let mut stack = vec![root];
        while let Some(pid) = stack.pop() {
            if alive.contains(&pid) {
                tree.push(pid);
            }
            if let Some(kids) = children.get(&pid) {
                stack.extend(kids.iter().copied());
            }
        }
        if tree.is_empty() {
            return;
        }
        // Children before parents, so killing a parent doesn't reparent its
        // children out of reach before they are killed too.
        for pid in tree.into_iter().rev() {
            let _ = Command::new("kill")
                .args(["-KILL", &pid.to_string()])
                .status();
        }
    }
}

/// Kills a child as the test ends, also when the test fails first.
#[allow(dead_code, reason = "each test binary uses only some of this module")]
pub struct Ends(pub std::process::Child);

impl Drop for Ends {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Kills the process `pid` as the test ends, also when the test fails first.
#[cfg(target_os = "linux")]
#[allow(dead_code, reason = "each test binary uses only some of this module")]
pub struct Killed(pub String);

#[cfg(target_os = "linux")]
impl Drop for Killed {
    fn drop(&mut self) {
        let _ = Command::new("kill").args(["-KILL", &self.0]).status();
    }
}

/// The manifest of a package named `name`.
#[allow(dead_code, reason = "each test binary uses only some of this module")]
pub fn manifest(name: &str) -> String {
    format!("[package]\nname = \"{name}\"\nversion = \"0.0.0\"\nedition = \"2024\"\n")
}

/// Writes a workspace of crates into `root`, each a name and the `lib.rs` it
/// holds, with its lockfile.
#[allow(dead_code, reason = "each test binary uses only some of this module")]
pub fn crates(root: &Path, crates: &[(&str, &str)]) {
    let members: Vec<String> = crates.iter().map(|(name, _)| format!("{name:?}")).collect();
    let root_manifest = format!(
        "[workspace]\nmembers = [{}]\nresolver = \"3\"\n",
        members.join(", ")
    );
    write(root, "Cargo.toml", &root_manifest);
    for (name, source) in crates {
        write(root, &format!("{name}/Cargo.toml"), &manifest(name));
        write(root, &format!("{name}/src/lib.rs"), source);
    }
    lockfile(root);
}

/// Writes a workspace into `root` like this repository's, with every crate
/// under `crates/`, and a binary `ap` whose `main.rs` is `ap`. Then writes
/// `files`, each a path in `root` and what it holds, over what is there, and
/// the lockfile.
#[allow(dead_code, reason = "each test binary uses only some of this module")]
pub fn workspace<'a>(
    root: &Path,
    ap: &str,
    files: impl IntoIterator<Item = &'a (&'a str, &'a str)>,
) {
    write(
        root,
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/*\"]\nresolver = \"3\"\n",
    );
    write(root, ".gitignore", "/target\n");
    write(root, "crates/ap/Cargo.toml", &manifest("ap"));
    write(root, "crates/ap/src/main.rs", ap);
    for (path, content) in files {
        write(root, path, content);
    }
    lockfile(root);
}

/// What `guest/os/pin.toml` holds for the layer `name`, as the pin orders its
/// layers, `minimal` first. Its digest is the same for each architecture, so
/// that a test is the same on both.
#[allow(dead_code, reason = "each test binary uses only some of this module")]
pub fn os_pin(name: &str, sha256: &str) -> String {
    let pin =
        format!("version = \"1\"\nurl = \"https://example.com/{name}\"\nsha256 = \"{sha256}\"\n");
    let x86_64 = match name {
        "minimal" => pin.clone(),
        above => format!("[{above}]\n{pin}"),
    };
    format!("{x86_64}\n[{name}_arm64]\n{pin}\n")
}

/// Writes `content` to `path` in `root`, with the directories it needs.
#[allow(dead_code, reason = "each test binary uses only some of this module")]
pub fn write(root: &Path, path: &str, content: &str) {
    let path = root.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

/// Writes the lockfile of the workspace in `root`. Clears `rustc-wrapper` as a
/// second guard so a confined test creating a workspace inside `target/` works
/// even when `.cargo/worktree.toml` is present and Landlock blocks
/// `scripts/worktree-cargo.sh`.
#[allow(dead_code, reason = "each test binary uses only some of this module")]
pub fn lockfile(root: &Path) {
    let output = Command::new("cargo")
        .arg("generate-lockfile")
        .current_dir(root)
        .env("CARGO_HOME", cargo_home())
        .env_remove("RUSTC_WRAPPER")
        .env("CARGO_BUILD_RUSTC_WRAPPER", "")
        .env("PATH", path(&[]))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// The start of a crate from `crates`, with a `meet` for its tests. It meets
/// the test at the FIFO `name` in the workspace, as `meet` above does, but
/// fails if the other side doesn't open it within a minute, so that a run the
/// test gave up on still ends. Once the other side has, a reader waits for its
/// byte without a limit, and fails when that side closes the FIFO instead.
/// Only macOS can lose that end, as `meet` above says, and leave a run that
/// the test gave up on.
#[allow(dead_code, reason = "each test binary uses only some of this module")]
pub const MEET: &str = r#"#![cfg(test)]

fn meet(name: &str, write: bool) {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join(name);
    let (met, done) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut options = std::fs::OpenOptions::new();
        let _ = met.send(options.read(!write).write(write).open(&path).unwrap());
    });
    let limit = std::time::Duration::from_secs(60);
    let mut file = done.recv_timeout(limit).expect("nothing came");
    if write {
        std::io::Write::write_all(&mut file, b"\n").unwrap();
    } else {
        std::io::Read::read_exact(&mut file, &mut [0]).unwrap();
    }
}
"#;

/// The frame of `boat exec` in which the command ended with `code`, as `boat`
/// 1.0.129 printed it.
#[allow(dead_code, reason = "each test binary uses only some of this module")]
pub fn exited(code: u8) -> String {
    format!(
        "{{\"exitCode\":{code},\"signal\":null,\"status\":\"exited\",\"stderrOffset\":19,\"stdoutOffset\":22,\"type\":\"exit\"}}\n"
    )
}

/// Asserts that each call a fake `boat` recorded turned off its automatic
/// update, and that the calls, without it, start as `expected` says.
#[allow(dead_code, reason = "each test binary uses only some of this module")]
#[track_caller]
pub fn assert_boat_calls(calls: Vec<String>, expected: &[&str]) {
    for call in &calls {
        assert!(
            call.starts_with("1 "),
            "a call to `boat` had its automatic update on: {call}"
        );
    }
    let calls: Vec<&str> = calls.iter().map(|call| &call[2..]).collect();
    assert_eq!(calls.len(), expected.len(), "{calls:#?}");
    for (call, expected) in calls.iter().zip(expected) {
        assert!(call.starts_with(expected), "{call} isn't {expected}");
    }
}

/// A slice of the user manager for one test, stopped (and any runtime drop-ins
/// reverted) when dropped. A slice outlives the scopes in it, and a dash in its
/// name would nest it.
#[cfg(target_os = "linux")]
#[allow(dead_code, reason = "each test binary uses only some of this module")]
pub struct Slice {
    name: String,
    revert: bool,
}

#[cfg(target_os = "linux")]
#[allow(dead_code, reason = "each test binary uses only some of this module")]
impl Slice {
    pub fn new(test: &str) -> Self {
        Slice {
            name: format!("xtask_{test}_{}.slice", std::process::id()),
            revert: false,
        }
    }

    pub fn with_properties(test: &str, properties: &[&str]) -> Self {
        let slice = Slice {
            name: format!("xtask_{test}_{}.slice", std::process::id()),
            revert: true,
        };
        let set = Command::new("systemctl")
            .args(["--user", "set-property", "--runtime", &slice.name])
            .args(properties)
            .output()
            .unwrap();
        assert!(
            set.status.success(),
            "{}",
            String::from_utf8_lossy(&set.stderr)
        );
        slice
    }

    pub fn name(&self) -> &str {
        &self.name
    }
}

#[cfg(target_os = "linux")]
impl Drop for Slice {
    fn drop(&mut self) {
        let _ = Command::new("systemctl")
            .args(["--user", "stop", &self.name])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if self.revert {
            let _ = Command::new("systemctl")
                .args(["--user", "revert", &self.name])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }
}
