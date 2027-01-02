//! A home of its own for a check that runs a real `ap`, so that `ap` reads
//! none of the owner's files and fetches nothing.

use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{self, ChildStdout, Command, Output, Stdio};
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant};

use ap::fetch;
use ap::store::Store;

use crate::started::Started;
use crate::{guest_binary, kernel, sha256, target};

/// The file in the scratch that `SSL_CERT_FILE` names, once it exists.
const ROOTS: &str = "roots.pem";

/// A home with the kernel and OS layers in its store and the fake harness in
/// its download cache, and the `ap` of this host to run in it.
pub struct Scratch {
    /// Where the scratch keeps all it holds, each agent's build context
    /// among it.
    pub root: PathBuf,
    /// `HOME`.
    pub home: PathBuf,
    /// `XDG_RUNTIME_DIR`, where `ap` keeps the sockets of active runs, and
    /// a compositor on the host its own. In a scratch that this process
    /// made, it is a short link, because a socket's address holds about 104
    /// bytes, fewer than a deep checkout's target directory needs.
    pub runtime: PathBuf,
    ap: PathBuf,
    /// How long each `ap` may take before `timeout` stops it, and any VM it
    /// holds with it. A guard against a hang.
    timeout: Duration,
    /// Whether this process made it, and so removes it.
    owned: bool,
}

impl Scratch {
    /// A scratch named `name`, which this process's other scratches don't
    /// share, with the OS layers that `os` puts in a store,
    /// such as [`crate::os::put`]. Each `ap` may take `timeout`.
    pub fn new(name: &str, os: fn(&Path), timeout: Duration) -> Scratch {
        let root = target::tmp().join(format!("{name}-{}", process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        // Share sources and build contexts are canonical, so the check's
        // paths are too.
        let root = root.canonicalize().unwrap();
        let home = root.join("home");
        let data = home.join(".local/share/ap");
        let kernel = File::open(kernel::vmlinux()).unwrap();
        Store::new(&data)
            .put(fetch::kernel().sha256, kernel)
            .unwrap();
        os(&data);
        let cache = home.join(".cache/ap");
        fs::create_dir_all(&cache).unwrap();
        fs::copy(guest_binary::fake_harness(), cache.join(fake_digest())).unwrap();
        fs::create_dir_all(root.join("runtime")).unwrap();
        let runtime = PathBuf::from(format!("/tmp/t1-{name}-{}", process::id()));
        let _ = fs::remove_file(&runtime);
        symlink(root.join("runtime"), &runtime).unwrap();
        Scratch {
            root,
            home,
            runtime,
            ap: guest_binary::host_ap(),
            timeout,
            owned: true,
        }
    }

    /// The scratch that another process made at `root`, which also copied
    /// the static `ap` to `root/ap`, since this process may be unable to
    /// build it. Each `ap` may take `timeout`.
    pub fn open(root: &Path, timeout: Duration) -> Scratch {
        Scratch {
            root: root.to_owned(),
            home: root.join("home"),
            runtime: root.join("runtime"),
            ap: root.join("ap"),
            timeout,
            owned: false,
        }
    }

    /// Builds the agent `name` from `agentfile`, approving the grants it
    /// asks for, and returns what the build printed. Its harness is the
    /// fake one, at the version that the `AGENT <harness>:<version>` line
    /// names.
    pub fn build(&self, name: &str, agentfile: &str) -> String {
        self.build_locked(name, agentfile, "")
    }

    /// Builds the agent `name` as [`Scratch::build`] does, with `lock` after
    /// the harness's line in its lockfile.
    pub fn build_locked(&self, name: &str, agentfile: &str, lock: &str) -> String {
        let dir = self.root.join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("Agentfile"), agentfile).unwrap();
        let (harness, version) = agentfile
            .lines()
            .find_map(|line| line.strip_prefix("AGENT ")?.split_once(':'))
            .expect("no `AGENT <harness>:<version>`");
        let locked = match harness {
            "codex" => format!("{} - -", self.codex()),
            "antigravity" | "opencode" => self.targz(harness),
            _ => fake_digest().to_owned(),
        };
        fs::write(
            dir.join("Agentfile.lock"),
            format!("HARNESS {harness} {version} x86_64 {locked} arm64 {locked}\n{lock}"),
        )
        .unwrap();
        self.build_in(&dir, agentfile, &[])
    }

    /// Renames the directory of the agent `name` to `to`, beside it, and
    /// builds the agent there again.
    pub fn rename(&self, name: &str, to: &str) {
        let dir = self.root.join(to);
        fs::rename(self.root.join(name), &dir).unwrap();
        let agentfile = fs::read_to_string(dir.join("Agentfile")).unwrap();
        self.build_in(&dir, &agentfile, &["--replace", "-t", name]);
    }

    /// Builds the agent whose `agentfile` is in `dir`, with `options`,
    /// approving the grants it asks for, and returns what the build printed.
    fn build_in(&self, dir: &Path, agentfile: &str, options: &[&str]) -> String {
        let instructions = agentfile::parse(agentfile).unwrap();
        let grants = ap::approval::grants(&instructions, |text| {
            ap::paths::HostPath::resolve(text, dir, &self.home)
        })
        .unwrap();
        let approved = self.root.join("approved-grants");
        fs::write(&approved, grants.to_string()).unwrap();
        let approve = format!("--approve={}", approved.display());
        let built = self.ap(&[&["build", &approve], options, &[dir.to_str().unwrap()]].concat());
        assert_eq!(built.status.code(), Some(0), "{built:?}");
        let stdout = String::from_utf8(built.stdout.clone()).unwrap();
        // The store starts with the OS layers, so no build downloads one.
        let fetched = stdout.lines().any(|line| line.starts_with("fetched "));
        assert!(!fetched, "{built:?}");
        stdout
    }

    /// Puts the fake harness in the download cache as Codex publishes it, in
    /// one zstd frame, and returns that file's SHA-256 digest.
    fn codex(&self) -> String {
        let packed = self.root.join("codex.zst");
        let fake = fs::read(guest_binary::fake_harness()).unwrap();
        fs::write(&packed, store::compress(&fake, 1)).unwrap();
        let digest = sha256(&packed);
        fs::rename(&packed, self.home.join(".cache/ap").join(&digest)).unwrap();
        digest
    }

    /// Puts the fake harness in the download cache as Antigravity and
    /// OpenCode publish theirs, as a file named `harness` inside a
    /// gzip-compressed tar archive, and returns that archive's SHA-256 digest.
    fn targz(&self, harness: &str) -> String {
        let staging = self.root.join("stage");
        fs::create_dir_all(&staging).unwrap();
        fs::copy(guest_binary::fake_harness(), staging.join(harness)).unwrap();
        let packed = self.root.join("harness.tar.gz");
        let status = Command::new("tar")
            .arg("-czf")
            .arg(&packed)
            .arg("-C")
            .arg(&staging)
            .arg(harness)
            .status()
            .unwrap();
        assert!(status.success(), "tar failed: {status}");
        let _ = fs::remove_dir_all(&staging);
        let digest = sha256(&packed);
        fs::rename(&packed, self.home.join(".cache/ap").join(&digest)).unwrap();
        digest
    }

    /// The `ap` with `args`, under a timeout, with no input. Its
    /// environment holds only `HOME` and `XDG_RUNTIME_DIR`, and
    /// `SSL_CERT_FILE` once [`Scratch::trust`] wrote its file.
    pub fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new("timeout");
        command
            .args(["-k", "10", &self.timeout.as_secs().to_string()])
            .arg(&self.ap)
            .args(args)
            .env_clear()
            .env("HOME", &self.home)
            .env("XDG_RUNTIME_DIR", &self.runtime)
            .stdin(Stdio::null());
        let roots = self.root.join(ROOTS);
        if roots.exists() {
            command.env("SSL_CERT_FILE", roots);
        }
        command
    }

    /// Runs [`Scratch::command`] with `args`, and returns what it did.
    pub fn ap(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    /// A directory with a stand-in for your host's `xdg-open`, which adds the
    /// number of its arguments, each argument, and the signals it has blocked,
    /// a line each, to `opened`, and the `PATH` that finds it first.
    pub fn fake_opener(&self) -> (PathBuf, OsString) {
        let bin = self.root.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let opened = self.root.join("opened");
        let script = bin.join("xdg-open");
        fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$#\" \"$@\" >> '{0}'\nexec grep SigBlk /proc/self/status >> '{0}'\n",
                opened.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        let mut path = bin.into_os_string();
        path.push(":/usr/bin:/bin");
        (opened, path)
    }

    /// Makes `ap` trust `pem` too, as roots in the file that
    /// `SSL_CERT_FILE` names.
    pub fn trust(&self, pem: &str) {
        fs::write(self.root.join(ROOTS), pem).unwrap();
    }
}

/// What the stand-in from [`Scratch::fake_opener`] was given, once it holds
/// `lines` whole lines, which it waits `within` for, as a guard against a
/// hang.
pub fn opened_once(opened: &Path, lines: usize, within: Duration) -> String {
    let deadline = Instant::now() + within;
    loop {
        let text = fs::read_to_string(opened).unwrap_or_default();
        if text.bytes().filter(|byte| *byte == b'\n').count() >= lines {
            return text;
        }
        assert!(Instant::now() < deadline, "only {text:?} was opened");
        #[expect(
            clippy::disallowed_methods,
            reason = "polls for the condition it waits for"
        )]
        thread::sleep(Duration::from_millis(10));
    }
}

/// Fails unless `output` is a success that printed `stdout` and nothing on
/// standard error.
#[track_caller]
pub fn printed(output: &Output, stdout: &str) {
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        stdout,
        "{output:?}"
    );
    assert!(output.stderr.is_empty(), "{output:?}");
}

/// An `ap run` of the fake harness, once its harness has reported.
pub struct Run {
    /// The `ap run` process.
    pub process: Started,
    /// The harness's report, the first line the run printed.
    pub report: String,
    /// What the run prints after the report.
    pub stdout: BufReader<ChildStdout>,
    /// The run's name, which `ap ps` lists.
    pub name: String,
}

impl Run {
    /// Starts `command`, an `ap run` that [`Scratch::command`] made in
    /// `scratch`, with its standard output piped. Returns once the harness
    /// has reported, and fails if the run printed something else first,
    /// with what it printed on a piped standard error.
    pub fn start(scratch: &Scratch, command: &mut Command) -> Run {
        let mut process = Started(command.stdout(Stdio::piped()).spawn().unwrap());
        let mut stdout = BufReader::new(process.0.stdout.take().unwrap());
        let mut report = String::new();
        stdout.read_line(&mut report).unwrap();
        if !report.starts_with("{\"arguments\":") {
            let mut errors = String::new();
            if let Some(stderr) = process.0.stderr.as_mut() {
                stderr.read_to_string(&mut errors).unwrap();
            }
            panic!("no report: {report}{errors}");
        }
        let listed = String::from_utf8(scratch.ap(&["ps"]).stdout).unwrap();
        let row = listed.lines().nth(1).expect("ap ps lists the run");
        let name = row.split_whitespace().next().unwrap().to_owned();
        Run {
            process,
            report,
            stdout,
            name,
        }
    }
}

/// The fake harness's SHA-256 digest, which every build's lockfile pins.
fn fake_digest() -> &'static str {
    static DIGEST: OnceLock<String> = OnceLock::new();
    DIGEST.get_or_init(|| sha256(&guest_binary::fake_harness()))
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if self.owned {
            let _ = fs::remove_file(&self.runtime);
            let _ = fs::remove_dir_all(&self.root);
        }
    }
}
