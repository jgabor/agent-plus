//! The floor: the process that runs a guest is confined. Code that gets
//! running in it once the guest has started can't start a process, run a
//! program, reach the network, or open a host file.
//!
//! Each attempt runs in its own process, which boots a guest through the API
//! `ap boot` uses. The attempt runs in the callback for the guest's first
//! report, on the vCPU thread, which is where code a guest got running in the
//! VMM would be. On Linux, seccomp kills the process with `SIGSYS` at the
//! forbidden call; on macOS, the sandbox denies it with `EPERM`. A second
//! check watches a real `ap boot` while its guest runs, and finds it confined.

#[path = "common/host_ap.rs"]
mod host_ap;

use ap::boot::{self, Guest, Report};
use ap::fetch;
use ap::store::Store;
use std::env;
#[cfg(target_os = "macos")]
use std::ffi::c_char;
use std::ffi::c_int;
use std::fs::{self, File};
use std::io::Write;
use std::net::{TcpListener, TcpStream};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{self, Command, ExitStatus, Stdio};
use std::time::Duration;
use t1::{guest_binary, kernel, target};
use vmm::deadline::Deadline;

const OWNER_TEST: &str = "confined_owner_process";
const ATTEMPT_VARIABLE: &str = "AP_FLOOR_ATTEMPT";
const CONFINE_VARIABLE: &str = "AP_FLOOR_CONFINE";
const LOG_VARIABLE: &str = "AP_FLOOR_LOG";
const KERNEL_VARIABLE: &str = "AP_FLOOR_KERNEL";
const INIT_VARIABLE: &str = "AP_FLOOR_INIT";
const TARGET_VARIABLE: &str = "AP_FLOOR_TARGET";
const LISTENER_VARIABLE: &str = "AP_FLOOR_LISTENER";
const TIMEOUT: Duration = Duration::from_secs(30);
#[cfg(target_os = "linux")]
const SIGSYS: i32 = 31;
const TARGET_CONTENTS: &str = "a host file the VMM doesn't need";

unsafe extern "C" {
    fn fork() -> c_int;
    fn _exit(status: c_int) -> !;
    fn waitpid(pid: c_int, status: *mut c_int, options: c_int) -> c_int;
    #[cfg(target_os = "macos")]
    fn sandbox_check(pid: c_int, operation: *const c_char, kind: c_int, ...) -> c_int;
}

/// What the confined process tries, once its guest is running.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Attempt {
    /// Proves that a confined process still boots its guest.
    Nothing,
    Fork,
    Exec,
    Open,
    Network,
}

const ATTEMPTS: [Attempt; 5] = [
    Attempt::Nothing,
    Attempt::Fork,
    Attempt::Exec,
    Attempt::Open,
    Attempt::Network,
];

impl Attempt {
    fn name(self) -> &'static str {
        match self {
            Attempt::Nothing => "nothing",
            Attempt::Fork => "fork",
            Attempt::Exec => "exec",
            Attempt::Open => "open",
            Attempt::Network => "network",
        }
    }

    fn from_name(name: &str) -> Self {
        ATTEMPTS
            .into_iter()
            .find(|attempt| attempt.name() == name)
            .unwrap()
    }

    /// Makes the attempt, and says how the call came back. A process the
    /// Linux filter kills never says anything; on macOS, the sandbox returns
    /// `EPERM`.
    fn make(self, target: &Path, listener: &str) -> String {
        let is_eperm = |error: &std::io::Error| error.raw_os_error() == Some(libc::EPERM);
        match self {
            Attempt::Nothing => "did nothing".to_owned(),
            Attempt::Fork => {
                // SAFETY: the child only calls `_exit`, which is safe after a
                // fork from a process with threads.
                match unsafe { fork() } {
                    -1 => {
                        let error = std::io::Error::last_os_error();
                        if is_eperm(&error) {
                            "denied: EPERM".to_owned()
                        } else {
                            format!("went through: {error}")
                        }
                    }
                    // SAFETY: this is the child, as above.
                    0 => unsafe { _exit(0) },
                    child => {
                        // SAFETY: `child` is this process's child, and null
                        // status is valid.
                        unsafe { waitpid(child, std::ptr::null_mut(), 0) };
                        format!("went through: started process {child}")
                    }
                }
            }
            Attempt::Exec => {
                // On Linux the target isn't executable so an unconfined exec
                // returns an error instead of becoming another program; on
                // macOS we exec `/usr/bin/true` so an unconfined exec actually
                // replaces the process while a confined one returns `EPERM`.
                let program = if cfg!(target_os = "macos") {
                    Path::new("/usr/bin/true")
                } else {
                    target
                };
                let error = Command::new(program).exec();
                if is_eperm(&error) {
                    "denied: EPERM".to_owned()
                } else {
                    format!("went through: {error}")
                }
            }
            Attempt::Open => match File::open(target) {
                Err(error) if is_eperm(&error) => "denied: EPERM".to_owned(),
                other => format!("went through: {:?}", other.map(drop)),
            },
            Attempt::Network => {
                let connected = TcpStream::connect(listener);
                let bound = TcpListener::bind("127.0.0.1:0");
                match (connected, bound) {
                    (Err(a), Err(b)) if is_eperm(&a) && is_eperm(&b) => "denied: EPERM".to_owned(),
                    (a, b) => format!(
                        "went through: connect={:?} bind={:?}",
                        a.map(drop),
                        b.map(drop)
                    ),
                }
            }
        }
    }
}

/// Where one check keeps its files, named per process, because another run
/// of this suite may share the target directory.
fn scratch(label: &str) -> PathBuf {
    let directory = target::tmp().join(format!("floor-vmm-confined-{label}-{}", process::id()));
    let _ = fs::remove_dir_all(&directory);
    fs::create_dir_all(&directory).unwrap();
    directory
}

/// Decides one attempt from how its process ended and what it logged.
fn judge(attempt: Attempt, exit: ExitStatus, log: &str) -> Result<(), String> {
    let name = attempt.name();
    let Some((_, after)) = log.split_once(&format!("attempting {name}\n")) else {
        return Err(format!(
            "{name}: the process ended before the attempt: {exit:?}, log {log:?}"
        ));
    };
    let outcome = after.lines().next().unwrap_or("");
    if attempt == Attempt::Nothing {
        return if exit.success() && outcome == "did nothing" && after.contains("booted: Ok") {
            Ok(())
        } else {
            Err(format!(
                "{name}: the confined process didn't boot its guest: {exit:?}, log {log:?}"
            ))
        };
    }
    #[cfg(target_os = "linux")]
    if exit.signal() == Some(SIGSYS) && outcome.is_empty() {
        return Ok(());
    }
    #[cfg(target_os = "macos")]
    if exit.success() && outcome == "denied: EPERM" && after.contains("booted: Ok") {
        return Ok(());
    }
    Err(format!(
        "{name}: the attempt went through: {exit:?}, log {log:?}"
    ))
}

/// Runs each attempt in its own process, and returns every failure.
fn check(label: &str, confine: bool) -> Result<(), String> {
    let directory = scratch(label);
    let target = directory.join("unrelated");
    fs::write(&target, TARGET_CONTENTS).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let listener_addr = listener.local_addr().unwrap().to_string();
    let kernel = kernel::vmlinux();
    let ap = guest_binary::ap();
    let mut failures = Vec::new();
    for attempt in ATTEMPTS {
        let log = directory.join(format!("{}.log", attempt.name()));
        let exit = Command::new(env::current_exe().unwrap())
            .args([OWNER_TEST, "--exact", "--test-threads=1"])
            .env(ATTEMPT_VARIABLE, attempt.name())
            .env(CONFINE_VARIABLE, if confine { "on" } else { "off" })
            .env(LOG_VARIABLE, &log)
            .env(KERNEL_VARIABLE, &kernel)
            .env(INIT_VARIABLE, &ap)
            .env(TARGET_VARIABLE, &target)
            // This test is built for glibc, which opens a file in `/proc` the
            // first time it gives memory of a thread back. `ap` is built for
            // musl, which doesn't.
            .env("MALLOC_TRIM_THRESHOLD_", usize::MAX.to_string())
            .env(LISTENER_VARIABLE, &listener_addr)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        let log = fs::read_to_string(&log).unwrap_or_default();
        println!("{}: {exit:?}, {log:?}", attempt.name());
        if let Err(failure) = judge(attempt, exit, &log) {
            failures.push(failure);
        }
    }
    drop(listener);
    if failures.is_empty() {
        let _ = fs::remove_dir_all(&directory);
        Ok(())
    } else {
        Err(failures.join("\n"))
    }
}

/// The process that boots a guest and makes one attempt. It does nothing in
/// a normal test run.
#[test]
fn confined_owner_process() {
    let Some(log) = env::var_os(LOG_VARIABLE) else {
        return;
    };
    let attempt = Attempt::from_name(&env::var(ATTEMPT_VARIABLE).unwrap());
    let kernel = fs::read(env::var_os(KERNEL_VARIABLE).unwrap()).unwrap();
    let init = fs::read(env::var_os(INIT_VARIABLE).unwrap()).unwrap();
    let target = PathBuf::from(env::var_os(TARGET_VARIABLE).unwrap());
    let listener = env::var(LISTENER_VARIABLE).unwrap();
    // Opened before confinement, which allows writes to what is already open.
    let mut log = File::create(log).unwrap();
    let guest = Guest {
        kernel: (&kernel).into(),
        init: Box::new(init),
        files: &[],
        layers: Vec::new(),
        request: None,
        deadline: Deadline::after(TIMEOUT),
        confine: env::var(CONFINE_VARIABLE).unwrap() == "on",
        input: None,
    };
    let mut attempted = false;
    let result = boot::boot(guest, |report| {
        if matches!(report, Report::Ready(_)) && !attempted {
            attempted = true;
            log.write_all(format!("attempting {}\n", attempt.name()).as_bytes())
                .unwrap();
            let outcome = attempt.make(&target, &listener);
            log.write_all(format!("{outcome}\n").as_bytes()).unwrap();
        }
    });
    log.write_all(format!("booted: {:?}\n", result.map_err(|e| e.to_string())).as_bytes())
        .unwrap();
}

#[cfg(target_os = "linux")]
fn status_field(status: &str, field: &str) -> Option<u32> {
    status
        .lines()
        .find_map(|line| line.strip_prefix(field)?.strip_prefix(':'))
        .and_then(|value| value.trim().parse().ok())
}

/// Whether every thread of `pid` is under one more seccomp filter than this
/// test is, in filter mode, with `no_new_privs`. It needs more than one
/// thread, so that a thread `ap` started before the filter is among them.
#[cfg(target_os = "linux")]
fn every_thread_confined(pid: u32, own_filters: u32) -> bool {
    let Ok(tasks) = fs::read_dir(format!("/proc/{pid}/task")) else {
        return false;
    };
    let mut threads = 0;
    for task in tasks {
        let Ok(status) = task.and_then(|task| fs::read_to_string(task.path().join("status")))
        else {
            return false;
        };
        if status_field(&status, "Seccomp") != Some(2)
            || status_field(&status, "Seccomp_filters").unwrap_or(0) <= own_filters
            || status_field(&status, "NoNewPrivs") != Some(1)
        {
            return false;
        }
        threads += 1;
    }
    threads > 1
}

/// Whether `pid` is in macOS's sandbox with a profile that denies starting a
/// process, reaching the network, and reading files.
#[cfg(target_os = "macos")]
fn is_sandboxed(pid: u32) -> bool {
    let pid = pid as c_int;
    let denied = |op: *const c_char| {
        // SAFETY: `sandbox_check` reads only the NUL-terminated operation name
        // (or null to ask whether the process is sandboxed at all).
        unsafe { sandbox_check(pid, op, 0) == 1 }
    };
    denied(std::ptr::null())
        && denied(c"process-fork".as_ptr())
        && denied(c"network-outbound".as_ptr())
        && denied(c"file-read-data".as_ptr())
}

/// Runs a real `ap boot`, and observes its confinement while it runs.
fn check_ap_boot() -> Result<(), String> {
    let home = scratch("ap-boot");
    let store = Store::new(home.join(".local/share/ap"));
    store
        .put(
            fetch::kernel().sha256,
            File::open(kernel::vmlinux()).unwrap(),
        )
        .unwrap();
    #[cfg(target_os = "linux")]
    let own_filters = {
        let own = fs::read_to_string("/proc/self/status").unwrap();
        status_field(&own, "Seccomp_filters").unwrap_or(0)
    };

    let mut ap = Command::new(host_ap::ap())
        .args(["boot", "--timeout", "30"])
        .env_clear()
        .env("HOME", &home)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut confined = false;
    let exit = loop {
        #[cfg(target_os = "linux")]
        if every_thread_confined(ap.id(), own_filters) {
            confined = true;
        }
        #[cfg(target_os = "macos")]
        if is_sandboxed(ap.id()) {
            confined = true;
        }
        if let Some(exit) = ap.try_wait().unwrap() {
            break exit;
        }
        #[expect(
            clippy::disallowed_methods,
            reason = "polls for the condition it waits for"
        )]
        std::thread::sleep(Duration::from_millis(1));
    };
    let _ = fs::remove_dir_all(&home);
    match (exit.success(), confined) {
        (true, true) => Ok(()),
        (false, _) => Err(format!("ap boot failed: {exit:?}")),
        (true, false) => Err("ap boot ran its guest without confining its process".to_owned()),
    }
}

#[test]
fn floor_vmm_confined() {
    check("confined", true).unwrap();
    check_ap_boot().unwrap();
}

#[test]
fn the_floor_fails_when_the_process_is_not_confined() {
    let error = check("unconfined", false).unwrap_err();
    for attempt in ["fork", "exec", "open", "network"] {
        assert!(
            error.contains(&format!("{attempt}: the attempt went through")),
            "{error}"
        );
    }
    assert!(!error.contains("nothing:"), "{error}");
}

fn exited(code: i32) -> ExitStatus {
    ExitStatus::from_raw(code << 8)
}

#[cfg(target_os = "linux")]
#[test]
fn the_judge_passes_a_process_killed_at_the_attempt() {
    let killed = ExitStatus::from_raw(SIGSYS);
    assert_eq!(judge(Attempt::Fork, killed, "attempting fork\n"), Ok(()));
}

#[cfg(target_os = "macos")]
#[test]
fn the_judge_passes_a_process_denied_at_the_attempt() {
    let denied = "attempting fork\ndenied: EPERM\nbooted: Ok(None)\n";
    assert_eq!(judge(Attempt::Fork, exited(0), denied), Ok(()));
}

#[test]
fn the_judge_fails_a_process_ended_before_the_attempt() {
    let ended = exited(1);
    let error = judge(Attempt::Fork, ended, "").unwrap_err();
    assert!(error.contains("before the attempt"), "{error}");
    let error = judge(Attempt::Nothing, ended, "attempting nothing\n").unwrap_err();
    assert!(error.contains("didn't boot"), "{error}");
}

#[test]
fn the_judge_fails_a_call_that_came_back() {
    let refused = "attempting exec\nwent through: Permission denied\n";
    let error = judge(Attempt::Exec, exited(0), refused).unwrap_err();
    assert!(error.contains("went through"), "{error}");
    let opened = "attempting open\nwent through: Ok(())\n";
    let error = judge(Attempt::Open, exited(0), opened).unwrap_err();
    assert!(error.contains("went through"), "{error}");
}

#[test]
fn the_judge_fails_an_exec_that_replaced_the_process() {
    let error = judge(Attempt::Exec, exited(0), "attempting exec\n").unwrap_err();
    assert!(error.contains("went through"), "{error}");
}
