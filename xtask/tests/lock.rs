//! Runs `xtask run`, and plays the part of a bench by locking the same files.
//!
//! Its tests read the whole tree, because they run `xtask`, cargo, and git
//! on it.

#[cfg(target_os = "linux")]
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
#[cfg(target_os = "linux")]
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Output, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

mod common;

const HOLD_ENV: &str = "XTASK_ACTIVITY_HELD";
const PLACE_ENV: &str = "XTASK_PLACE_HELD";
const PLACES_ENV: &str = "XTASK_PLACES";
const AT_ONCE_ENV: &str = "XTASK_PACKAGES_AT_ONCE";
/// What a run keeps from when it asks for a place until it has one.
const PLACE_QUEUE: &str = "places.lock";
/// What a run keeps from when it asks for the activity lock until it has it.
const TURNSTILE: &str = "turnstile.lock";

fn workspace(name: &str) -> PathBuf {
    let root = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("lock")
        .join(name);
    if root.exists() {
        fs::remove_dir_all(&root).unwrap();
    }
    fs::create_dir_all(root.join("target/xtask")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = []\nresolver = \"3\"\n",
    )
    .unwrap();
    fs::write(root.join("SPEC.md"), "# A\n\nOne.\n").unwrap();
    root
}

fn lock_path(root: &Path, name: &str) -> PathBuf {
    root.join("target/xtask").join(name)
}

fn lock_file(root: &Path, name: &str) -> File {
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(lock_path(root, name))
        .unwrap()
}

fn activity(root: &Path) -> File {
    lock_file(root, "activity.lock")
}

fn turnstile(root: &Path) -> File {
    lock_file(root, TURNSTILE)
}

fn xtask(root: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_xtask"));
    command
        .args(args)
        .current_dir(root)
        .env("CARGO_HOME", common::cargo_home())
        .env_remove(HOLD_ENV)
        .env_remove(PLACE_ENV)
        .env_remove(PLACES_ENV)
        .env_remove(AT_ONCE_ENV)
        .env_remove("CARGO_TARGET_DIR");
    command
}

fn run(root: &Path, args: &[&str]) -> Output {
    let mut all = vec!["run"];
    all.extend_from_slice(args);
    xtask(root, &all).output().unwrap()
}

/// `xtask run` holding the lock, with a child that has said it started.
struct Holder {
    child: Child,
    stdin: ChildStdin,
    _stdout: BufReader<ChildStdout>,
}

fn start_holder(root: &Path, target: &str) -> Holder {
    start_holder_in(root, 2, target)
}

/// A holder in a host with this many places, whose target directory is
/// `target` in `root`. A run with a target directory of its own stands for a
/// run in another checkout, which shares the places and the lock.
fn start_holder_in(root: &Path, places: usize, target: &str) -> Holder {
    let mut child = xtask(root, &["run", "sh", "-c", "echo held; read line"])
        .env(PLACES_ENV, places.to_string())
        .env("CARGO_TARGET_DIR", root.join(target))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    stdout.read_line(&mut line).unwrap();
    assert_eq!(line, "held\n");
    Holder {
        child,
        stdin,
        _stdout: stdout,
    }
}

impl Holder {
    fn finish(mut self) {
        writeln!(self.stdin).unwrap();
        assert!(self.child.wait().unwrap().success());
    }
}

/// Releases what `child` waits for once it waits, and checks that it then
/// passes. `queue` is the lock in `root` that a run keeps while it waits, and
/// that one which doesn't wait lets go at once. At `TURNSTILE`, this process
/// holds the activity lock, and Linux shows that the child waits for it.
fn assert_blocked_until_released(
    root: &Path,
    mut child: Child,
    queue: &str,
    release: impl FnOnce(),
) {
    let path = lock_path(root, queue);
    common::wait_until("it never got to the lock", || {
        common::locked(&path) || child.try_wait().unwrap().is_some()
    });
    assert!(child.try_wait().unwrap().is_none(), "it didn't wait");
    #[cfg(target_os = "linux")]
    if queue == TURNSTILE {
        common::wait_for_a_waiter(&lock_path(root, "activity.lock"));
    }
    release();
    assert!(child.wait().unwrap().success());
}

fn is_locked(file: &File) -> bool {
    matches!(file.try_lock(), Err(std::fs::TryLockError::WouldBlock))
}

#[test]
fn run_passes_when_the_command_passes() {
    let root = workspace("passes");
    assert_eq!(run(&root, &["true"]).status.code(), Some(0));
}

/// The command runs with a home of its own in the target directory. Cargo and
/// rustup keep the homes they would find in the caller's, as they take an
/// empty variable for an unset one. The toolchain comes first on `PATH`,
/// because rustup's proxy would look for it in that home.
#[test]
fn run_gives_the_command_a_scratch_home() {
    let root = workspace("scratch-home");
    let caller = root.join("caller");
    let output = xtask(&root, &["run", "env"])
        .envs(common::caller(&caller))
        .env("PATH", common::path(&[]))
        .env("CARGO_HOME", "")
        .env_remove("RUSTUP_HOME")
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{err}");
    common::assert_scratch_home(
        &String::from_utf8_lossy(&output.stdout),
        &root.join("target"),
        &caller.join(".cargo"),
        &caller.join(".rustup"),
    );
}

#[test]
fn run_fails_when_the_command_fails() {
    let root = workspace("fails");
    assert_eq!(run(&root, &["false"]).status.code(), Some(1));
}

#[test]
fn run_passes_arguments_through() {
    let root = workspace("arguments");
    let output = run(&root, &["sh", "-c", "echo \"$1\"", "_", "a b"]);
    assert_eq!(String::from_utf8_lossy(&output.stdout), "a b\n");
}

#[test]
fn run_without_a_command_is_bad_usage() {
    let root = workspace("no-command");
    assert_eq!(run(&root, &[]).status.code(), Some(2));
}

#[test]
fn a_command_that_cannot_start_is_a_problem() {
    let root = workspace("missing");
    let output = run(&root, &["no-such-program-here"]);
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("no-such-program-here"));
}

/// A workspace whose `ap` prints the guest that it was built with, beside a
/// package that `ap` isn't in. Its configuration is this repository's, which
/// Cargo reads from the directories above it.
#[cfg(target_os = "macos")]
fn workspace_with_ap(name: &str) -> PathBuf {
    let root = workspace(name);
    let package = |name: &str, main: &str| {
        let source = root.join(name).join("src");
        fs::create_dir_all(&source).unwrap();
        let manifest = format!("[package]\nname = \"{name}\"\nedition = \"2024\"\n");
        fs::write(root.join(name).join("Cargo.toml"), manifest).unwrap();
        fs::write(source.join("main.rs"), main).unwrap();
    };
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"ap\", \"other\"]\nresolver = \"3\"\n",
    )
    .unwrap();
    package(
        "ap",
        "#[cfg(target_os = \"macos\")]\n\
         static GUEST: &[u8] = include_bytes!(env!(\"AP_GUEST\"));\n\
         #[cfg(not(target_os = \"macos\"))]\n\
         static GUEST: &[u8] = b\"\";\n\
         fn main() {\n    std::io::Write::write_all(&mut std::io::stdout(), GUEST).unwrap();\n}\n",
    );
    package("other", "fn main() {}\n");
    root
}

/// The same run signs the `ap` that Cargo starts, through the repository's
/// runner, which leaves one that is signed already as it is.
#[cfg(target_os = "macos")]
#[test]
fn on_macos_a_run_that_builds_ap_puts_the_guest_s_inside_and_signs_it() {
    use std::os::unix::fs::MetadataExt;
    const EM_AARCH64: u16 = 183;
    let root = workspace_with_ap("guest-inside");
    let output = run(&root, &["cargo", "run", "--quiet", "--package", "ap"]);
    let err = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{err}");
    let packed = root.join("inside.gz");
    fs::write(&packed, &output.stdout).unwrap();
    let guest = Command::new("gzip")
        .args(["--decompress", "--stdout"])
        .arg(&packed)
        .output()
        .unwrap();
    assert!(guest.status.success(), "{guest:?}");
    assert!(guest.stdout.starts_with(b"\x7fELF"), "{err}");
    assert_eq!(guest.stdout[18..20], EM_AARCH64.to_le_bytes());

    let ap = root.join("target/debug/ap");
    let signature = Command::new("codesign")
        .args(["--display", "--entitlements", "-", "--xml"])
        .arg(&ap)
        .output()
        .unwrap();
    let entitlements = String::from_utf8_lossy(&signature.stdout);
    assert!(
        entitlements.contains("com.apple.security.hypervisor"),
        "{signature:?}"
    );

    // Signing puts a new file in the program's place.
    let inode = || fs::metadata(&ap).unwrap().ino();
    let signed = inode();
    let ours = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let again = Command::new(ours.join("harness/sign-macos.sh"))
        .arg(&ap)
        .output()
        .unwrap();
    assert!(again.status.success(), "{again:?}");
    assert_eq!(inode(), signed, "it was signed again");
}

#[cfg(target_os = "macos")]
#[test]
fn on_macos_a_guest_that_does_not_build_fails_the_run() {
    let root = workspace_with_ap("guest-broken");
    let main = root.join("ap/src/main.rs");
    fs::write(
        &main,
        "#[cfg(target_os = \"linux\")]\ncompile_error!(\"no guest\");\nfn main() {}\n",
    )
    .unwrap();
    let output = run(&root, &["cargo", "build"]);
    let err = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{err}");
    assert!(err.contains("no guest"), "{err}");
}

/// macOS has nothing that limits the memory of a whole process tree, so the
/// command runs without a limit, and the run says so.
#[cfg(target_os = "macos")]
#[test]
fn on_macos_a_run_says_it_has_no_memory_limit() {
    let root = workspace("memory-macos");
    let output = run(&root, &["sh", "-c", "echo ran"]);
    assert_eq!(String::from_utf8_lossy(&output.stdout), "ran\n");
    assert_eq!(output.status.code(), Some(0));
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("without a memory limit"),
        "{output:?}"
    );
}

#[cfg(target_os = "linux")]
/// Allocates about 256 MiB and stops, so that without a limit it says so and
/// exits 0 instead of taking the machine with it.
const ALLOCATE: &str =
    "x=aaaaaaaa; i=0; while [ $i -lt 25 ]; do x=$x$x; i=$((i+1)); done; echo survived";

#[cfg(target_os = "linux")]
#[test]
fn a_command_over_the_memory_limit_is_killed_and_xtask_fails() {
    let root = workspace("memory");
    let output = xtask(&root, &["run", "sh", "-c", ALLOCATE])
        .env("XTASK_MEMORY_MAX", "64M")
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&output.stdout), "");
    assert_eq!(output.status.code(), Some(1));
}

#[cfg(target_os = "linux")]
#[test]
fn a_command_under_the_memory_limit_is_left_alone() {
    let root = workspace("memory-roomy");
    let output = xtask(&root, &["run", "sh", "-c", ALLOCATE])
        .env("XTASK_MEMORY_MAX", "2G")
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&output.stdout), "survived\n");
    assert_eq!(output.status.code(), Some(0));
}

#[cfg(target_os = "linux")]
#[test]
fn an_empty_memory_limit_is_a_problem() {
    let root = workspace("memory-empty");
    let output = xtask(&root, &["run", "sh", "-c", "echo ran"])
        .env("XTASK_MEMORY_MAX", "")
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&output.stdout), "");
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("XTASK_MEMORY_MAX"));
}

#[cfg(target_os = "linux")]
#[test]
fn without_a_user_session_nothing_runs() {
    let root = workspace("no-session");
    let output = xtask(&root, &["run", "sh", "-c", "echo ran"])
        .env("XDG_RUNTIME_DIR", root.join("no-such-directory"))
        .env_remove("DBUS_SESSION_BUS_ADDRESS")
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&output.stdout), "");
    assert_eq!(output.status.code(), Some(1));
}

/// Prints the cgroup of the job, and then of `xtask`, which started it.
#[cfg(target_os = "linux")]
const CGROUPS: &str = "cut -d: -f3 /proc/self/cgroup; cut -d: -f3 /proc/$PPID/cgroup";

/// Limits set on the caller's slice must reach the job, so it can't land in
/// the user manager's `app.slice` instead.
#[cfg(target_os = "linux")]
#[test]
fn a_job_stays_in_the_slice_of_its_caller() {
    let root = workspace("slice");
    let slice = common::Slice::new("lock");
    let output = Command::new("systemd-run")
        .args(["--user", "--scope", "--quiet", "--collect"])
        .arg(format!("--slice={}", slice.name()))
        .arg("--")
        .arg(env!("CARGO_BIN_EXE_xtask"))
        .args(["run", "sh", "-c", CGROUPS])
        .current_dir(&root)
        .env_remove(HOLD_ENV)
        .env_remove("CARGO_TARGET_DIR")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(output.status.code(), Some(0), "{stdout}");
    let parents: Vec<&str> = stdout
        .lines()
        .map(|cgroup| cgroup.rsplit_once('/').unwrap().0)
        .collect();
    assert_eq!(parents.len(), 2, "{stdout}");
    assert!(
        parents[1].ends_with(&format!("/{}", slice.name())),
        "{stdout}"
    );
    assert_eq!(parents[0], parents[1], "{stdout}");
}

#[test]
fn a_program_that_is_not_executable_is_a_problem() {
    let root = workspace("not-executable");
    fs::write(root.join("plain"), "").unwrap();
    let output = run(&root, &["./plain"]);
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("./plain"));
}

#[test]
fn a_script_whose_interpreter_is_missing_is_a_problem() {
    let root = workspace("missing-interpreter");
    let script = root.join("script");
    fs::write(&script, "#!/no/such/interpreter\necho ran\n").unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    let output = run(&root, &["./script"]);
    assert_eq!(String::from_utf8_lossy(&output.stdout), "");
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("/no/such/interpreter"));
}

/// The kernel ends the interpreter's name at a NUL, takes it as bytes, and
/// runs a script whose name is cut off at 256 bytes with `sh` instead. The
/// kernel on macOS starts none of these, and its file systems refuse a name
/// that isn't UTF-8.
#[cfg(target_os = "linux")]
#[test]
fn a_script_the_kernel_can_start_is_left_alone() {
    let root = workspace("odd-interpreters");
    let odd = root.join(OsStr::from_bytes(b"true-\xff"));
    std::os::unix::fs::symlink("/bin/true", &odd).unwrap();
    let long = format!("#!/{}\nexit 0\n", "x".repeat(300));
    let cases: [(&str, Vec<u8>); 3] = [
        ("nul", b"#!/bin/true\0ignored\n".to_vec()),
        ("bytes", [b"#!", odd.as_os_str().as_bytes(), b"\n"].concat()),
        ("long", long.into_bytes()),
    ];
    for (name, body) in cases {
        let script = root.join(name);
        fs::write(&script, body).unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        let output = run(&root, &[&format!("./{name}")]);
        assert_eq!(output.status.code(), Some(0), "{name}: {output:?}");
    }
}

#[test]
fn run_passes_stdin_through() {
    let root = workspace("stdin");
    let mut child = xtask(&root, &["run", "cat"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(b"hello\n").unwrap();
    let output = child.wait_with_output().unwrap();
    assert_eq!(String::from_utf8_lossy(&output.stdout), "hello\n");
    assert_eq!(output.status.code(), Some(0));
}

/// `xtask run true` in a host with this many places, whose target directory
/// is `target` in `root`.
fn waiter(root: &Path, places: usize, target: &str) -> Child {
    xtask(root, &["run", "true"])
        .env(PLACES_ENV, places.to_string())
        .env("CARGO_TARGET_DIR", root.join(target))
        .spawn()
        .unwrap()
}

#[test]
fn a_run_past_the_places_waits_for_one_to_free() {
    let root = workspace("places-full");
    let first = start_holder_in(&root, 2, "a");
    let second = start_holder_in(&root, 2, "b");
    let third = waiter(&root, 2, "c");
    assert_blocked_until_released(&root, third, PLACE_QUEUE, || second.finish());
    first.finish();
}

#[test]
fn a_killed_holder_frees_its_place() {
    let root = workspace("place-killed");
    let mut holder = start_holder_in(&root, 1, "target");
    let other = waiter(&root, 1, "other");
    assert_blocked_until_released(&root, other, PLACE_QUEUE, || {
        holder.child.kill().unwrap();
        holder.child.wait().unwrap();
    });
}

/// The record has only the parent's take of the place, and its release.
#[test]
fn a_nested_xtask_shares_its_parents_place() {
    let root = workspace("place-nested");
    let script = format!("exec timeout 20 {} run true", env!("CARGO_BIN_EXE_xtask"));
    let output = xtask(&root, &["run", "sh", "-c", &script])
        .env(PLACES_ENV, "1")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let lines = record(&root.join("target/xtask"));
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert!(
        lines[0].contains("\"command\":[\"run\",\"sh\""),
        "{lines:?}"
    );
}

/// Takes the lock within a while, or says that it couldn't.
fn takes_within(file: &File, limit: Duration) -> bool {
    let deadline = std::time::Instant::now() + limit;
    while std::time::Instant::now() < deadline {
        if file.try_lock().is_ok() {
            return true;
        }
        #[expect(
            clippy::disallowed_methods,
            reason = "polls for the condition it waits for"
        )]
        thread::sleep(Duration::from_millis(20));
    }
    false
}

/// One waiting for a place holds nothing a bench needs, so the bench goes
/// first once the holders are done, and the waiter goes after the bench. Only
/// Linux shows that the waiter waits for the bench. Elsewhere, it says so.
#[test]
fn a_bench_does_not_wait_for_a_run_waiting_for_a_place() {
    let root = workspace("place-bench");
    let holder = start_holder_in(&root, 1, "target");
    let (mut later, stderr) = waiter_heard(&root, 1, "other");
    let queue = lock_path(&root, PLACE_QUEUE);
    common::wait_until("it never waited for a place", || common::locked(&queue));
    let pending = turnstile(&root);
    assert!(takes_within(&pending, Duration::from_secs(30)));
    holder.finish();
    let bench = activity(&root);
    assert!(
        takes_within(&bench, Duration::from_secs(30)),
        "the bench waited for a run that waits for a place"
    );
    hear(&stderr, "waiting for the activity lock");
    #[cfg(target_os = "linux")]
    common::wait_for_a_waiter(&lock_path(&root, TURNSTILE));
    assert!(
        later.try_wait().unwrap().is_none(),
        "it ran during the bench"
    );
    drop((bench, pending));
    assert!(later.wait().unwrap().success());
}

#[test]
fn a_holder_shares_the_lock() {
    let root = workspace("shared");
    let holder = start_holder(&root, "target");
    let other = start_holder(&root, "other");
    let probe = activity(&root);
    assert!(is_locked(&probe));
    other.finish();
    assert!(is_locked(&probe));
    holder.finish();
    assert!(!is_locked(&probe));
}

#[test]
fn a_killed_holder_releases_the_lock() {
    let root = workspace("killed");
    let mut holder = start_holder(&root, "target");
    let probe = activity(&root);
    assert!(is_locked(&probe));
    holder.child.kill().unwrap();
    holder.child.wait().unwrap();
    assert!(!is_locked(&probe));
}

#[test]
fn a_running_bench_blocks_a_new_holder() {
    let root = workspace("bench-running");
    let bench = activity(&root);
    bench.lock().unwrap();
    let child = xtask(&root, &["run", "true"]).spawn().unwrap();
    assert_blocked_until_released(&root, child, TURNSTILE, || bench.unlock().unwrap());
}

/// Only Linux shows that the run waits. Elsewhere, this takes its word.
#[test]
fn a_pending_bench_blocks_a_new_holder() {
    let root = workspace("bench-pending");
    let bench = turnstile(&root);
    bench.lock().unwrap();
    let (child, stderr) = waiter_heard(&root, 1, "target");
    heard_waiting(child, stderr, || {
        #[cfg(target_os = "linux")]
        common::wait_for_a_waiter(&lock_path(&root, TURNSTILE));
        bench.unlock().unwrap();
    });
}

#[test]
fn a_pending_bench_does_not_block_a_nested_xtask() {
    let root = workspace("nested");
    let script = format!(
        "echo held; read line; exec timeout 20 {} run true",
        env!("CARGO_BIN_EXE_xtask")
    );
    let mut child = xtask(&root, &["run", "sh", "-c", &script])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    stdout.read_line(&mut line).unwrap();
    let bench = turnstile(&root);
    bench.lock().unwrap();
    writeln!(stdin).unwrap();
    assert!(child.wait().unwrap().success());
}

#[test]
fn score_waits_for_a_running_bench() {
    let root = workspace("score-waits");
    let bench = activity(&root);
    bench.lock().unwrap();
    let child = xtask(&root, &["score"])
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    assert_blocked_until_released(&root, child, TURNSTILE, || bench.unlock().unwrap());
}

#[test]
fn gate_waits_for_a_running_bench() {
    let root = packages("gate-waits", &[("demo", "pub fn f() {}\n")]);
    let bench = activity(&root);
    bench.lock().unwrap();
    let child = xtask(&root, &["gate"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    assert_blocked_until_released(&root, child, TURNSTILE, || bench.unlock().unwrap());
}

fn git(root: &Path, args: &[&str]) {
    let status = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(args)
        .current_dir(root)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?}");
}

/// Makes `root` a repository on `branch`, with no commit.
fn git_init(root: &Path, branch: &str) {
    git(root, &["init", "-q", "-b", branch]);
}

#[test]
fn a_repository_keeps_the_lock_in_its_shared_git_directory() {
    let root = workspace("in-git");
    git_init(&root, "main");
    assert_eq!(run(&root, &["true"]).status.code(), Some(0));
    assert!(root.join(".git/xtask/activity.lock").exists());
    assert!(root.join(".git/xtask/turnstile.lock").exists());
}

/// The lines of the record of the places in the lock directory `directory`.
fn record(directory: &Path) -> Vec<String> {
    fs::read_to_string(directory.join("places.log"))
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

/// The number that `line` of the record gives for `key`.
fn number(line: &str, key: &str) -> u64 {
    let name = format!("\"{key}\":");
    let at = line
        .find(&name)
        .unwrap_or_else(|| panic!("no {key}: {line}"))
        + name.len();
    let digits: String = line[at..]
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    digits
        .parse()
        .unwrap_or_else(|_| panic!("{key} isn't a number: {line}"))
}

/// Milliseconds since 1970, as the record writes a time.
fn now() -> u64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    u64::try_from(since.as_millis()).unwrap()
}

/// A run that takes a place adds a line to the record as it takes it, and
/// another as it lets it go. They name its command, its worktree, its branch,
/// and its PID, and when it asked for the place, got it, and let it go.
#[test]
fn a_run_records_when_it_takes_its_place_and_lets_it_go() {
    let root = workspace("record");
    git_init(&root, "topic");
    let before = now();
    let mut child = xtask(&root, &["run", "true"]).spawn().unwrap();
    let pid = u64::from(child.id());
    assert!(child.wait().unwrap().success());
    let after = now();
    let lines = record(&root.join(".git/xtask"));
    let [take, release] = &lines[..] else {
        panic!("{lines:?}");
    };
    let worktree = fs::canonicalize(&root).unwrap();
    for named in [
        "\"place\":0".to_string(),
        "\"command\":[\"run\",\"true\"]".to_string(),
        format!("\"worktree\":\"{}\"", worktree.display()),
        "\"branch\":\"topic\"".to_string(),
    ] {
        assert!(take.contains(&named), "{named} isn't in {take}");
    }
    assert_eq!(number(take, "pid"), pid, "{take}");
    assert_eq!(number(release, "pid"), pid, "{release}");
    assert_eq!(
        number(take, "take"),
        number(release, "release"),
        "{lines:?}"
    );
    let times = [
        before,
        number(take, "asked"),
        number(take, "got"),
        number(release, "released"),
        after,
    ];
    assert!(times.is_sorted(), "{times:?}: {lines:?}");
}

/// What `xtask places` prints in `root`, given `args`.
fn places(root: &Path, args: &[&str]) -> String {
    let output = xtask(root, &[&["places"][..], args].concat())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    String::from_utf8(output.stdout).unwrap()
}

/// The row of `command` in what `places` printed, its words one space apart.
fn row(printed: &str, command: &str) -> String {
    let row = (printed.lines())
        .find(|line| line.ends_with(&format!("  {command}")))
        .unwrap_or_else(|| panic!("no row for {command}: {printed}"));
    row.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// A holder that dies writes no release. While its PID runs, `places` names
/// it as a holder now. Once it doesn't, its hold ended without a release.
#[test]
fn a_holder_that_dies_ends_its_hold_without_a_release() {
    let root = workspace("record-killed");
    let mut holder = start_holder_in(&root, 1, "target");
    let held = format!("pid {} holds place 0, for ", holder.child.id());
    let before = places(&root, &[]);
    assert!(before.contains(&held), "{before}");
    holder.child.kill().unwrap();
    holder.child.wait().unwrap();
    let after = places(&root, &[]);
    assert!(!after.contains(&held), "{after}");
    assert!(after.contains("\nNothing holds a place now.\n"), "{after}");
    let killed = row(&after, "xtask run sh -c \"echo held; read line\"");
    assert!(killed.starts_with("1 1 0s 0s "), "{after}");
}

/// `places` counts the holds that got a place in the last 24 hours, or as
/// many as `--since` says, by command: how many, how many ended without a
/// release, how long they held it in all and at most, and how long they
/// waited. The command that held most comes first. A merge's reservations of
/// the last place count apart, and those that overlap count as one. Then
/// `places` names each hold that is open.
#[test]
fn places_sums_each_commands_holds() {
    let root = workspace("places");
    let empty = places(&root, &[]);
    let none = "No run took a place in the last 24 hours.\n\nNothing holds a place now.\n";
    assert_eq!(empty, none);
    let (now, minute) = (now(), 60_000);
    let hour = 60 * minute;
    let take = |number: u8, pid: u32, place: &str, command: &str, asked: u64, got: u64| {
        format!(
            "{{\"take\":{number},\"pid\":{pid},\"place\":{place},\"command\":[{command}],\"worktree\":\"/w\",\"branch\":\"b\",\"asked\":{},\"got\":{}}}",
            now - asked,
            now - got
        )
    };
    let release = |number: u8, pid: u32, released: u64| {
        format!(
            "{{\"release\":{number},\"pid\":{pid},\"released\":{}}}",
            now - released
        )
    };
    let (gate, merge, me) = ("\"gate\"", "\"merge\",\"9\"", std::process::id());
    let reserved = "\"reserved\"";
    let lines = [
        take(0, 1, "0", gate, 30 * hour + 4 * minute, 30 * hour),
        release(0, 1, 30 * hour - 10 * minute),
        take(0, 2, "0", gate, 3 * hour + minute, 3 * hour),
        release(0, 2, 3 * hour - 10 * minute),
        take(0, 3, "1", gate, 2 * hour, 2 * hour),
        release(0, 3, 2 * hour - 20 * minute),
        // A merge reserves the place for 15 minutes, twice over, and its
        // proof takes it.
        take(0, 4, reserved, merge, hour, hour),
        take(1, 4, reserved, merge, 55 * minute, 55 * minute),
        take(2, 4, "1", merge, 54 * minute, 53 * minute),
        release(2, 4, 46 * minute),
        release(0, 4, 50 * minute),
        release(1, 4, 45 * minute),
        take(0, 5, reserved, "\"merge\",\"10\"", 40 * minute, 40 * minute),
        release(0, 5, 35 * minute),
        // No process has this PID.
        take(
            0,
            999_999_999,
            "0",
            "\"run\",\"sleep\",\"9\"",
            30 * minute,
            30 * minute,
        ),
        take(
            0,
            me,
            "1",
            "\"run\",\"cargo\",\"test\"",
            3 * minute,
            2 * minute,
        ),
    ];
    let record = lines.join("\n") + "\n";
    fs::write(root.join("target/xtask/places.log"), record).unwrap();

    let printed = places(&root, &[]);
    assert!(
        printed.starts_with("What took a place in the last 24 hours"),
        "{printed}"
    );
    let rows = [
        ("xtask gate", "2 0 30m 00s 20m 00s 1m 00s"),
        (
            "xtask merge, reserving the last place",
            "2 0 20m 00s 15m 00s 0s",
        ),
        ("xtask merge", "1 0 7m 00s 7m 00s 1m 00s"),
        ("xtask run sleep 9", "1 1 0s 0s 0s"),
    ];
    for (command, counts) in rows {
        assert_eq!(
            row(&printed, command),
            format!("{counts} {command}"),
            "{printed}"
        );
    }
    let order: Vec<usize> = (rows.iter())
        .map(|(command, _)| printed.find(&format!("  {command}\n")).unwrap())
        .collect();
    assert!(order.is_sorted(), "{printed}");
    // It counts up to when `places` runs.
    let open = row(&printed, "xtask run cargo test");
    assert!(open.starts_with("1 0 "), "{printed}");
    assert!(open.ends_with(" 1m 00s xtask run cargo test"), "{printed}");
    let held = format!("\nHeld now:\n\npid {me} holds place 1, for ");
    assert!(printed.contains(&held), "{printed}");
    assert!(
        printed.ends_with(": xtask run cargo test, in /w, on b\n"),
        "{printed}"
    );
    assert!(!printed.contains("pid 999999999"), "{printed}");

    let printed = places(&root, &["--since", "48"]);
    assert!(
        printed.starts_with("What took a place in the last 48 hours"),
        "{printed}"
    );
    let gates = row(&printed, "xtask gate");
    assert_eq!(gates, "3 0 40m 00s 20m 00s 5m 00s xtask gate", "{printed}");
}

#[test]
fn places_takes_only_a_whole_number_of_hours_above_0() {
    let root = workspace("places-usage");
    for args in [
        &["--since", "0"][..],
        &["--since", "1.5"],
        &["--since"],
        &["x"],
    ] {
        let output = xtask(&root, &[&["places"][..], args].concat())
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2), "{args:?}: {output:?}");
    }
}

/// A run that can't write to the record says so on stderr, as it takes its
/// place and as it lets it go, and its command runs all the same.
#[test]
fn a_run_that_cannot_write_the_record_says_so_and_goes_on() {
    let root = workspace("record-unwritable");
    fs::create_dir(root.join("target/xtask/places.log")).unwrap();
    let output = run(&root, &["sh", "-c", "echo ran"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(String::from_utf8_lossy(&output.stdout), "ran\n");
    let stderr = String::from_utf8_lossy(&output.stderr);
    let said = stderr.matches("note: couldn't write to the record of the places");
    assert_eq!(said.count(), 2, "{stderr}");
}

/// Once the record's first line is 8 days old, the next line written drops
/// each line older than 7 days. Until then, the record keeps them.
#[test]
fn the_record_drops_lines_older_than_7_days() {
    let root = workspace("record-old");
    let (now, hour) = (now(), 3_600_000);
    let day = 24 * hour;
    let line =
        |pid: u32, ago: u64| format!("{{\"release\":0,\"pid\":{pid},\"released\":{}}}", now - ago);
    let (old, older, kept) = (
        line(1, 8 * day + hour),
        line(2, 7 * day + hour),
        line(3, 7 * day - hour),
    );
    let path = root.join("target/xtask/places.log");
    fs::write(&path, format!("{older}\n{kept}\n")).unwrap();
    assert_eq!(run(&root, &["true"]).status.code(), Some(0));
    let lines = record(&root.join("target/xtask"));
    assert_eq!(lines[..2], [older.clone(), kept.clone()], "{lines:?}");
    assert_eq!(lines.len(), 4, "{lines:?}");

    fs::write(&path, format!("{old}\n{older}\n{kept}\n")).unwrap();
    assert_eq!(run(&root, &["true"]).status.code(), Some(0));
    let lines = record(&root.join("target/xtask"));
    assert_eq!(lines[0], kept, "{lines:?}");
    assert_eq!(lines.len(), 3, "{lines:?}");
}

#[test]
fn a_hold_on_another_workspace_does_not_count() {
    let root = workspace("other-hold");
    let bench = activity(&root);
    bench.lock().unwrap();
    let child = xtask(&root, &["run", "true"])
        .env(HOLD_ENV, "/some/other/lock/directory")
        .spawn()
        .unwrap();
    assert_blocked_until_released(&root, child, TURNSTILE, || bench.unlock().unwrap());
}

#[test]
fn tests_run_by_score_inherit_its_hold() {
    let root = packages(
        "score-inherits",
        &[(
            "demo",
            "// spec(A): One.\n#[test]\nfn one() {\n    assert!(std::env::var_os(\"XTASK_ACTIVITY_HELD\").is_some());\n}\n",
        )],
    );
    let output = xtask(&root, &["score"]).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&output.stdout), "spec 1 of 1\n");
}

/// Takes the lock on another thread, and gives it back once it holds it, or
/// `None` at the limit.
fn take(file: File) -> Option<File> {
    let (taken, held) = std::sync::mpsc::channel();
    thread::spawn(move || {
        file.lock().unwrap();
        let _ = taken.send(file);
    });
    held.recv_timeout(common::LIMIT).ok()
}

/// A workspace of packages, each a name and the `lib.rs` it holds.
fn packages(name: &str, crates: &[(&str, &str)]) -> PathBuf {
    let root = workspace(name);
    common::crates(&root, crates);
    root
}

/// A workspace of two packages, whose tests run a package at a time. The tests
/// of whichever runs first say so at the FIFO `ready`, and then wait at `go`.
/// The second package's tests write `second`.
fn two_packages(name: &str) -> PathBuf {
    let test = format!(
        "{}\n// spec(A): One.\n#[test]\nfn takes_turns() {{\n    let marks = std::path::Path::new(env!(\"CARGO_MANIFEST_DIR\")).join(\"..\");\n    if std::fs::File::create_new(marks.join(\"first\")).is_ok() {{\n        meet(\"ready\", true);\n        meet(\"go\", false);\n    }} else {{\n        std::fs::write(marks.join(\"second\"), \"\").unwrap();\n    }}\n}}\n",
        common::MEET
    );
    let root = packages(name, &[("a", &test), ("b", &test)]);
    for fifo in ["ready", "go"] {
        common::fifo(&root.join(fifo));
    }
    root
}

/// macOS can lose the end of a FIFO whose writer comes and goes while its
/// reader opens it, so a meeting mustn't wait for that end. Another open copy
/// of the FIFO that can write holds it back the same way, every time.
#[test]
fn a_meeting_at_a_fifo_does_not_wait_for_its_end() {
    let root = workspace("meet-without-end");
    let fifo = root.join("meet");
    common::fifo(&fifo);
    let _open = common::keep_open(&fifo);
    let writer = {
        let fifo = fifo.clone();
        thread::spawn(move || common::meet(&fifo, true))
    };
    common::meet(&fifo, false);
    writer.join().unwrap();
}

/// `xtask score`, which runs each spec-bearing package's tests, in a host with
/// this many places, a package at a time.
fn score(root: &Path, places: usize) -> Child {
    xtask(root, &["score"])
        .env(PLACES_ENV, places.to_string())
        .env(AT_ONCE_ENV, "1")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap()
}

/// Stops a run that kept what the test waited for, so the test can fail.
fn kept(mut run: Child, what: &str) -> ! {
    let _ = run.kill();
    let _ = run.wait();
    panic!("{what}");
}

#[test]
fn a_test_run_lets_a_waiting_bench_go_between_packages() {
    let root = two_packages("bench-between");
    let run = score(&root, 2);
    common::meet(&root.join("ready"), false);
    let pending = turnstile(&root);
    pending.lock().unwrap();
    common::meet(&root.join("go"), true);
    let Some(bench) = take(activity(&root)) else {
        kept(run, "the run kept the activity lock for its next package");
    };
    assert!(
        !root.join("second").exists(),
        "the next package ran before the bench"
    );
    drop((bench, pending));
    let mut run = run;
    assert!(run.wait().unwrap().success());
    assert!(root.join("second").exists());
}

/// The merge slot's holder keeps `ahead.lock` while it waits for a place.
#[test]
fn a_test_run_gives_its_place_to_the_merge_slots_holder_between_packages() {
    let root = two_packages("place-between");
    let run = score(&root, 1);
    common::meet(&root.join("ready"), false);
    let ahead = lock_file(&root, "ahead.lock");
    ahead.lock().unwrap();
    common::meet(&root.join("go"), true);
    let Some(place) = take(lock_file(&root, "place-0.lock")) else {
        kept(run, "the run kept its place for its next package");
    };
    assert!(
        !root.join("second").exists(),
        "the next package ran before the merge slot's holder had the place"
    );
    drop((place, ahead));
    let mut run = run;
    assert!(run.wait().unwrap().success());
    assert!(root.join("second").exists());
}

/// A merge keeps `reserved.lock` shared while it waits for the merge slot or
/// holds it, as the test does here. A run that holds the last place gives it
/// up before its next package, and waits for the first, which another run
/// holds. The record has the release of the place it gave up, and its take
/// back.
#[test]
fn a_test_run_gives_the_last_place_up_between_packages_while_a_merge_waits() {
    let root = two_packages("reserved-between");
    let other = lock_file(&root, "place-0.lock");
    other.lock().unwrap();
    let run = score(&root, 2);
    common::meet(&root.join("ready"), false);
    let merge = lock_file(&root, "reserved.lock");
    merge.lock_shared().unwrap();
    common::meet(&root.join("go"), true);
    let Some(place) = take(lock_file(&root, "place-1.lock")) else {
        kept(run, "the run kept the last place for its next package");
    };
    assert!(
        !root.join("second").exists(),
        "the next package ran in the last place while a merge waited"
    );
    drop((place, merge));
    let mut run = run;
    assert!(run.wait().unwrap().success());
    assert!(root.join("second").exists());
    drop(other);
    let lines = record(&root.join("target/xtask"));
    let said: Vec<&str> = (lines.iter())
        .map(|line| line.split(",\"pid\"").next().unwrap())
        .collect();
    let taken_back = [
        "{\"take\":0",
        "{\"release\":0",
        "{\"take\":1",
        "{\"release\":1",
    ];
    assert_eq!(said, taken_back, "{lines:?}");
    assert!(lines[0].contains("\"place\":1"), "{lines:?}");
    assert!(lines[2].contains("\"place\":1"), "{lines:?}");
}

/// While a merge waits for the merge slot or holds it, which it shows by
/// keeping `reserved.lock` shared, a run that finds the first place held waits
/// for it, and leaves the last place free. So the proof under the slot has a
/// place as soon as it asks, as the test does once that run says it waits.
#[test]
fn a_run_leaves_the_last_place_free_while_a_merge_waits() {
    let root = workspace("reserved");
    let merge = lock_file(&root, "reserved.lock");
    merge.lock_shared().unwrap();
    let first = start_holder_in(&root, 2, "a");
    let (second, stderr) = waiter_heard(&root, 2, "b");
    let proof = lock_file(&root, "place-1.lock");
    let heard = heard_waiting(second, stderr, || {
        assert!(proof.try_lock().is_ok(), "a run took the last place");
        drop((proof, merge));
    });
    assert_eq!(count(&heard, "waiting for a place"), 1, "{heard:?}");
    first.finish();
}

/// Says at the FIFO `ready-<package>` that its tests run, waits at
/// `go-<package>`, and writes `done-<package>` as it ends.
fn waits_to_end(package: &str) -> String {
    format!(
        "{}\n// spec(A): One.\n#[test]\nfn waits_to_end() {{\n    meet(\"ready-{package}\", true);\n    meet(\"go-{package}\", false);\n    let marks = std::path::Path::new(env!(\"CARGO_MANIFEST_DIR\")).join(\"..\");\n    std::fs::write(marks.join(\"done-{package}\"), \"\").unwrap();\n}}\n",
        common::MEET
    )
}

const LAST: &str = "// spec(A): One.\n#[test]\nfn last() {\n    let marks = std::path::Path::new(env!(\"CARGO_MANIFEST_DIR\")).join(\"..\");\n    std::fs::write(marks.join(\"last\"), \"\").unwrap();\n}\n";

/// Three packages run side by side, and a bench comes while they run. After the
/// first ends, the run still keeps the activity lock while the third runs.
/// The bench has it once all three have ended, and before the last package
/// runs.
///
/// The run looks for waiting work each time a package ends. It is in the last
/// place, so it looks whether a merge reserves that place, and makes
/// `reserved.lock` if it is gone. So once it looks a second time, all that it
/// did as the first package ended is done.
///
/// The packages get ready in any order, and any time apart. The test keeps
/// each FIFO open, so a package that is ready long before another waits for
/// the test, and doesn't give up on it.
#[test]
fn a_test_run_side_by_side_lets_a_waiting_bench_go_before_its_next_package() {
    let (a, b, c) = (waits_to_end("a"), waits_to_end("b"), waits_to_end("c"));
    let root = packages(
        "bench-side-by-side",
        &[("a", &a), ("b", &b), ("c", &c), ("d", LAST)],
    );
    let mut open = Vec::new();
    for package in ["a", "b", "c"] {
        for fifo in ["ready", "go"] {
            let fifo = root.join(format!("{fifo}-{package}"));
            common::fifo(&fifo);
            open.push(common::keep_open(&fifo));
        }
    }
    let other = lock_file(&root, "place-0.lock");
    other.lock().unwrap();
    let mut run = xtask(&root, &["score"])
        .env(PLACES_ENV, "2")
        .env(AT_ONCE_ENV, "3")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    for package in ["a", "b", "c"] {
        common::meet(&root.join(format!("ready-{package}")), false);
    }
    let pending = turnstile(&root);
    pending.lock().unwrap();
    let (reserved, held) = (
        lock_path(&root, "reserved.lock"),
        lock_path(&root, "activity.lock"),
    );
    for package in ["a", "b"] {
        fs::remove_file(&reserved).unwrap();
        common::meet(&root.join(format!("go-{package}")), true);
        common::wait_until("the run never looked for waiting work", || {
            reserved.exists() || !common::locked(&held)
        });
        if !common::locked(&held) {
            kept(run, "the run let go of the activity lock while c still ran");
        }
    }
    common::meet(&root.join("go-c"), true);
    let Some(bench) = take(activity(&root)) else {
        kept(run, "the run kept the activity lock for its next package");
    };
    assert!(root.join("done-c").exists(), "c still ran");
    assert!(
        !root.join("last").exists(),
        "the next package ran before the bench"
    );
    drop((bench, pending));
    assert!(run.wait().unwrap().success());
    assert!(root.join("last").exists());
}

/// A channel that gets each line of `child`'s stderr, and ends as it closes.
fn stderr_lines(child: &mut Child) -> Receiver<String> {
    let stderr = BufReader::new(child.stderr.take().unwrap());
    let (line, lines) = std::sync::mpsc::channel();
    thread::spawn(move || {
        for text in stderr.lines() {
            let _ = line.send(text.unwrap());
        }
    });
    lines
}

/// The status and stderr of `xtask run` with `command`, in a host with one
/// place, from a target directory of its own. A run that waits for the place
/// fails the test instead of hanging it, and the limit only ends a test that
/// already failed.
fn exits_without_waiting(root: &Path, command: &[&str]) -> (Option<i32>, String) {
    let mut run = xtask(root, &[&["run"][..], command].concat())
        .env(PLACES_ENV, "1")
        .env("CARGO_TARGET_DIR", root.join("other"))
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let lines = stderr_lines(&mut run);
    let mut stderr = String::new();
    loop {
        match lines.recv_timeout(common::LIMIT) {
            Ok(text) => stderr += &(text + "\n"),
            Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => kept(run, "it waited for a place"),
        }
    }
    (run.wait().unwrap().code(), stderr)
}

/// A command that can't run is refused before the run waits for a place, so
/// it ends at once even when every place is held.
#[test]
fn a_bad_command_ends_at_once_while_every_place_is_held() {
    let root = workspace("bad-command-held");
    let holder = start_holder_in(&root, 1, "target");
    for (command, says) in [
        (&[][..], "needs a command"),
        (&["--help"][..], "--help"),
        (&["no-such-program-here"][..], "no-such-program-here"),
    ] {
        let (code, stderr) = exits_without_waiting(&root, command);
        assert_eq!(code, Some(2), "{command:?}: {stderr}");
        assert!(stderr.contains(says), "{command:?}: {stderr}");
        assert!(!stderr.contains("waiting"), "{command:?}: {stderr}");
    }
    holder.finish();
}

/// `xtask run true` with the target directory `target` in `root`, and a
/// channel that gets each line of its stderr.
fn waiter_heard(root: &Path, places: usize, target: &str) -> (Child, Receiver<String>) {
    let mut child = xtask(root, &["run", "true"])
        .env(PLACES_ENV, places.to_string())
        .env("CARGO_TARGET_DIR", root.join(target))
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let lines = stderr_lines(&mut child);
    (child, lines)
}

/// Reads stderr up to the line that says the run waits, which the run prints
/// before it waits, so this needs no fixed wait. Then lets the run go on, and
/// returns everything the run printed on stderr. A run that never says it
/// waits is stopped, and the limit only ends a test that already failed.
fn heard_waiting(mut child: Child, lines: Receiver<String>, release: impl FnOnce()) -> Vec<String> {
    let mut heard = Vec::new();
    loop {
        let Ok(line) = lines.recv_timeout(common::LIMIT) else {
            kept(child, &format!("it never said it waits: {heard:?}"));
        };
        let waits = line.contains("waiting");
        heard.push(line);
        if waits {
            break;
        }
    }
    release();
    let status = child.wait().unwrap();
    heard.extend(lines);
    assert!(status.success(), "{heard:?}");
    heard
}

fn count(heard: &[String], text: &str) -> usize {
    heard.iter().filter(|line| line.contains(text)).count()
}

#[test]
fn a_run_that_waits_for_a_place_says_so_once_and_how_long_it_waited() {
    let root = workspace("says-place");
    let holder = start_holder_in(&root, 1, "target");
    let (child, stderr) = waiter_heard(&root, 1, "other");
    let heard = heard_waiting(child, stderr, || holder.finish());
    assert_eq!(count(&heard, "waiting for a place"), 1, "{heard:?}");
    assert_eq!(count(&heard, "waiting"), 1, "{heard:?}");
    assert_eq!(count(&heard, "waited "), 1, "{heard:?}");
}

#[test]
fn a_run_that_waits_for_its_target_directory_says_so_once_and_how_long_it_waited() {
    let root = workspace("says-target");
    let holder = start_holder_in(&root, 2, "target");
    let (child, stderr) = waiter_heard(&root, 2, "target");
    let heard = heard_waiting(child, stderr, || holder.finish());
    assert_eq!(
        count(&heard, "waiting for the target directory"),
        1,
        "{heard:?}"
    );
    assert_eq!(count(&heard, "waiting"), 1, "{heard:?}");
    assert_eq!(count(&heard, "waited "), 1, "{heard:?}");
}

#[test]
fn a_run_that_waits_for_the_activity_lock_says_so_once_and_how_long_it_waited() {
    let root = workspace("says-activity");
    let bench = activity(&root);
    bench.lock().unwrap();
    let (child, stderr) = waiter_heard(&root, 1, "target");
    let heard = heard_waiting(child, stderr, || bench.unlock().unwrap());
    assert_eq!(
        count(&heard, "waiting for the activity lock"),
        1,
        "{heard:?}"
    );
    assert_eq!(count(&heard, "waiting"), 1, "{heard:?}");
    assert_eq!(count(&heard, "waited "), 1, "{heard:?}");
}

#[test]
fn a_run_that_does_not_wait_says_nothing_of_waits() {
    let root = workspace("says-nothing");
    let output = run(&root, &["true"]);
    assert_eq!(output.status.code(), Some(0));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stderr.contains("wait"), "{stderr}");
}

/// Reads `lines` up to one that holds `text`, and returns it. The limit only
/// ends a test that already failed.
fn hear(lines: &Receiver<String>, text: &str) -> String {
    let mut heard = Vec::new();
    loop {
        let Ok(line) = lines.recv_timeout(common::LIMIT) else {
            panic!("it never said {text:?}: {heard:?}");
        };
        if line.contains(text) {
            return line;
        }
        heard.push(line);
    }
}

/// With the limit at 0 seconds, a bench that waits for a run's command gets
/// the activity lock while the command still runs. The command is held still
/// while the bench holds the lock, and so is a process it started in a
/// session of its own, as `cargo mutants` starts its tests. The command goes
/// on to finish once the bench ends. The run says why it paused, and that it
/// went on.
#[cfg(target_os = "linux")]
#[test]
fn a_run_pauses_its_command_for_a_bench_that_waited_past_the_limit() {
    let root = workspace("give-way");
    let script = "echo $$; setsid sh -c 'echo $$; exec sleep 1000' & read line; echo went on";
    let mut run = common::Ends(
        xtask(&root, &["run", "sh", "-c", script])
            .env("XTASK_GIVE_WAY_SECONDS", "0")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut stdin = run.0.stdin.take().unwrap();
    let mut stdout = BufReader::new(run.0.stdout.take().unwrap());
    let lines = stderr_lines(&mut run.0);
    let mut line = || {
        let mut line = String::new();
        stdout.read_line(&mut line).unwrap();
        line
    };
    let command = line().trim().to_string();
    // Said once it has a session of its own.
    let apart = common::Killed(line().trim().to_string());

    let pending = turnstile(&root);
    pending.lock().unwrap();
    let bench = activity(&root);
    assert!(
        takes_within(&bench, common::LIMIT),
        "the bench never got the lock"
    );
    let paused = hear(&lines, "pauses the command");
    assert!(paused.contains("because a bench has waited"), "{paused}");
    // A process can be in uninterruptible sleep for a moment, and stop as it
    // wakes.
    common::wait_until("the command ran during the bench", || {
        common::state(&command) == "T"
    });
    common::wait_until("its session ran during the bench", || {
        common::state(&apart.0) == "T"
    });

    drop((bench, pending));
    let went_on = hear(&lines, "goes on");
    assert!(went_on.contains("after a pause of"), "{went_on}");
    writeln!(stdin).unwrap();
    assert_eq!(line(), "went on\n");
    assert!(run.0.wait().unwrap().success());
    assert_ne!(common::state(&apart.0), "T", "its session stayed still");
}

/// Runs `cargo` in `worktree` as a worker does, outside any `xtask`, with what
/// runs these tests left out. `cargo xtask` there is the `xtask` under test.
#[cfg(target_os = "linux")]
fn plain_cargo(worktree: &Path, args: &[&str]) -> Output {
    Command::new("cargo")
        .args(args)
        .current_dir(worktree)
        .env("PATH", common::path(&[]))
        .env("CARGO_HOME", common::cargo_home())
        .env("REAL_XTASK", env!("CARGO_BIN_EXE_xtask"))
        .env_remove("XTASK_STARTED")
        .env_remove(HOLD_ENV)
        .env_remove(PLACE_ENV)
        .env_remove(PLACES_ENV)
        .env_remove("CARGO_TARGET_DIR")
        .output()
        .unwrap()
}

/// In a worker's worktree, a `cargo` that `xtask` didn't start is refused
/// before it compiles, lints, or runs a test, even one that is already built,
/// and takes no place. One under `cargo xtask run` takes that run's place and
/// no other. The same holds in a copy of the worktree whose files lost their
/// permission to run, as `cargo mutants` makes on btrfs, and in a worktree
/// inside another. Setting up the main checkout changes nothing there.
#[cfg(target_os = "linux")]
#[test]
fn a_plain_cargo_in_a_worktree_is_refused_and_one_under_run_takes_one_place() {
    let main = workspace("plain-cargo");
    let ours = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    for path in [".cargo/config.toml", ".gitignore"] {
        common::write(&main, path, &fs::read_to_string(ours.join(path)).unwrap());
    }
    fs::create_dir(main.join("scripts")).unwrap();
    for path in ["scripts/setup-worktree.sh", "scripts/worktree-cargo.sh"] {
        common::write_tool(
            &main.join(path),
            &fs::read_to_string(ours.join(path)).unwrap(),
        );
    }
    common::write(&main, "xtask/Cargo.toml", &common::manifest("xtask"));
    common::write(
        &main,
        "xtask/src/main.rs",
        "use std::os::unix::process::CommandExt;\nfn main() {\n    let real = std::env::var_os(\"REAL_XTASK\").unwrap();\n    panic!(\"{}\", std::process::Command::new(real).args(std::env::args_os().skip(1)).exec());\n}\n",
    );
    common::crates(&main, &[("xtask", ""), ("demo", "#[test]\nfn one() {}\n")]);
    fs::remove_file(main.join("xtask/src/lib.rs")).unwrap();
    git_init(&main, "main");
    git(&main, &["add", "--all"]);
    git(&main, &["commit", "-q", "-m", "x"]);
    let worktree = main.join("target/7 x");
    git(&main, &["worktree", "add", "-q", "-b", "7-x", "target/7 x"]);
    let set_up = |checkout: &Path| {
        let status = Command::new("sh")
            .arg("scripts/setup-worktree.sh")
            .current_dir(checkout)
            .status()
            .unwrap();
        assert!(status.success());
    };
    set_up(&main);
    set_up(&worktree);
    assert!(!main.join(".cargo/worktree.toml").exists());
    // The fixture's own, because it can be inside a worktree that has one too.
    assert!(worktree.join(".cargo/worktree.toml").exists());
    let copy = main.join("target/copy");
    let status = Command::new("cp")
        .args(["-r", "--no-preserve=mode"])
        .args([&worktree, &copy])
        .status()
        .unwrap();
    assert!(status.success());

    let takes = || {
        let lines = record(&main.join(".git/xtask"));
        lines
            .iter()
            .filter(|line| line.contains("\"take\":"))
            .count()
    };
    let refused = |checkout: &Path, args: &[&str]| {
        let output = plain_cargo(checkout, args);
        let err = String::from_utf8_lossy(&output.stderr).into_owned();
        assert!(!output.status.success(), "cargo {args:?} ran: {err}");
        assert!(err.contains("`cargo xtask run`"), "{args:?}: {err}");
        err
    };
    for args in [
        &["build"][..],
        &["test"],
        &["clippy"],
        &["test", "--package", "xtask"],
        &["clippy", "--package", "xtask"],
    ] {
        refused(&worktree, args);
        refused(&copy, args);
    }
    assert_eq!(takes(), 0);

    let output = plain_cargo(
        &worktree,
        &["xtask", "run", "cargo", "test", "--package", "demo"],
    );
    let said = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{output:?}");
    assert!(said.contains("test one ... ok"), "{said}");
    assert_eq!(takes(), 1);

    let in_copy = format!("cd {} && cargo test --package demo", copy.display());
    let output = plain_cargo(&worktree, &["xtask", "run", "sh", "-c", &in_copy]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(takes(), 2);

    let err = refused(&worktree, &["test", "--package", "demo"]);
    assert!(!err.contains("Compiling"), "it was built already: {err}");
    assert_eq!(takes(), 2);

    let nested = worktree.join("target/8 x");
    git(
        &main,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "8-x",
            "target/7 x/target/8 x",
        ],
    );
    set_up(&nested);
    let output = plain_cargo(
        &nested,
        &["xtask", "run", "cargo", "test", "--package", "demo"],
    );
    assert!(output.status.success(), "{output:?}");
    assert_eq!(takes(), 3);
    let err = refused(&nested, &["test", "--package", "demo"]);
    assert!(!err.contains("Compiling"), "it was built already: {err}");
    assert_eq!(takes(), 3);
}
