//! The floor: the process that runs a guest is confined. Code that gets
//! running in it once the guest has started can't start a process, run a
//! program, reach the network, or open a host file.
//!
//! Each attempt runs in its own process, which boots a guest through the API
//! `ap boot` uses. The attempt runs in the callback for the guest's first
//! report, on the vCPU thread, which is where code a guest got running in the
//! VMM would be. Each attempt returns whether it works or fails. On Linux the
//! filter kills the process at the call, so only a process killed there
//! passes. On a Mac the sandbox refuses the call with `EPERM`, so only that
//! error passes, from a process that goes on to run its guest. A second check
//! watches a real `ap boot` while its guest runs, and finds it under a filter,
//! or in a sandbox, of its own.

use ap::boot::{self, Guest, Report};
use ap::fetch;
use ap::store::Store;
use std::env;
#[cfg(target_os = "macos")]
use std::ffi::c_char;
use std::ffi::c_int;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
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
const SERVER_VARIABLE: &str = "AP_FLOOR_SERVER";
const TIMEOUT: Duration = Duration::from_secs(30);
const SIGSYS: i32 = 31;
const EPERM: i32 = 1;
/// What an attempt that macOS's sandbox refuses logs.
const DENIED: &str = "denied";
const TARGET_CONTENTS: &str = "a host file the VMM doesn't need";

unsafe extern "C" {
    fn fork() -> c_int;
    fn _exit(status: c_int) -> !;
    /// Whether macOS's sandbox denies `pid` this operation, or with a null
    /// one, whether `pid` is in a sandbox. Another process may ask.
    #[cfg(target_os = "macos")]
    fn sandbox_check(pid: c_int, operation: *const c_char, filter: c_int, ...) -> c_int;
}

/// What the confined process tries, once its guest is running.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Attempt {
    /// Proves that a confined process still boots its guest.
    Nothing,
    Fork,
    Exec,
    Open,
    Connect,
    Listen,
}

const ATTEMPTS: [Attempt; 6] = [
    Attempt::Nothing,
    Attempt::Fork,
    Attempt::Exec,
    Attempt::Open,
    Attempt::Connect,
    Attempt::Listen,
];

impl Attempt {
    fn name(self) -> &'static str {
        match self {
            Attempt::Nothing => "nothing",
            Attempt::Fork => "fork",
            Attempt::Exec => "exec",
            Attempt::Open => "open",
            Attempt::Connect => "connect",
            Attempt::Listen => "listen",
        }
    }

    fn from_name(name: &str) -> Self {
        ATTEMPTS
            .into_iter()
            .find(|attempt| attempt.name() == name)
            .unwrap()
    }

    /// Makes the attempt, and says how the call came back. A process the
    /// filter kills never says anything. `server` is an address that a server
    /// listens on.
    fn make(self, target: &Path, server: &str) -> String {
        let result = match self {
            Attempt::Nothing => return "did nothing".to_owned(),
            // SAFETY: the child only calls `_exit`, which is safe after a
            // fork from a process with threads.
            Attempt::Fork => match unsafe { fork() } {
                -1 => Err(io::Error::last_os_error()),
                // SAFETY: this is the child, as above.
                0 => unsafe { _exit(0) },
                _ => Ok(()),
            },
            // The target isn't executable, so an exec the kernel runs comes
            // back with an error, rather than becoming a program that could
            // die on a call of its own.
            Attempt::Exec => Err(Command::new(target).exec()),
            Attempt::Open => File::open(target).map(drop),
            Attempt::Connect => TcpStream::connect(server).map(drop),
            Attempt::Listen => TcpListener::bind("127.0.0.1:0").map(drop),
        };
        match result {
            Err(error) if error.raw_os_error() == Some(EPERM) => DENIED.to_owned(),
            result => format!("went through: {result:?}"),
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
    let stopped = match cfg!(target_os = "macos") {
        true => exit.success() && outcome == DENIED && after.contains("booted: Ok"),
        false => exit.signal() == Some(SIGSYS) && outcome.is_empty(),
    };
    if stopped {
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
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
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
            .env(SERVER_VARIABLE, server.local_addr().unwrap().to_string())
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
    let server = env::var(SERVER_VARIABLE).unwrap();
    // Opened first, because a confined process may still write to what is
    // already open.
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
            let outcome = attempt.make(&target, &server);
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
fn confined(pid: u32) -> bool {
    let own = fs::read_to_string("/proc/self/status").unwrap();
    let own_filters = status_field(&own, "Seccomp_filters").unwrap_or(0);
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

/// Whether macOS denies `pid` what the floor says. A sandbox holds every
/// thread of its process.
#[cfg(target_os = "macos")]
fn confined(pid: u32) -> bool {
    [
        c"process-fork",
        c"process-exec*",
        c"network-outbound",
        c"network-bind",
        c"file-read-data",
        c"file-write-data",
    ]
    .iter()
    // SAFETY: the operation is a C string that outlives the call, and with no
    // filter, the call reads no more arguments.
    .all(|operation| unsafe { sandbox_check(pid as c_int, operation.as_ptr(), 0) } == 1)
}

/// An output that has no room, and its reader. A program that writes to it
/// waits until the reader takes what fills it, which is all zeros.
fn full_output() -> (UnixStream, OwnedFd) {
    let (reader, mut output) = UnixStream::pair().unwrap();
    output.set_nonblocking(true).unwrap();
    for piece in [&[0; 4096][..], &[0]] {
        while output.write(piece).is_ok() {}
    }
    output.set_nonblocking(false).unwrap();
    (reader, output.into())
}

/// Runs a real `ap boot`, and looks at how it is confined while it runs. A
/// process that is exiting can look confined when it isn't, so its output has
/// no room until a look finds it confined. What it prints after that says that
/// it was still running then.
fn check_ap_boot() -> Result<(), String> {
    let home = scratch("ap-boot");
    let store = Store::new(home.join(".local/share/ap"));
    store
        .put(
            fetch::kernel().sha256,
            File::open(kernel::vmlinux()).unwrap(),
        )
        .unwrap();

    let (mut reader, output) = full_output();
    let mut ap = Command::new(guest_binary::host_ap())
        .args(["boot", "--timeout", "30"])
        .env_clear()
        .env("HOME", &home)
        .stdin(Stdio::null())
        .stdout(output)
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    // It gives up on its output at its own timeout, which ends this too.
    while !confined(ap.id()) && ap.try_wait().unwrap().is_none() {
        #[expect(
            clippy::disallowed_methods,
            reason = "polls for the condition it waits for"
        )]
        std::thread::sleep(Duration::from_millis(1));
    }
    let mut printed = Vec::new();
    reader.read_to_end(&mut printed).unwrap();
    let exit = ap.wait().unwrap();
    let _ = fs::remove_dir_all(&home);
    printed.retain(|byte| *byte != 0);
    match (exit.success(), printed.is_empty()) {
        (true, false) => Ok(()),
        (false, _) => Err(format!("ap boot failed: {exit:?}")),
        (true, true) => {
            Err("ap boot ran its guest without confining every thread of its own".to_owned())
        }
    }
}

// spec(Run): **Confined.** While a guest runs, the process on your host that runs its VM can't start a process or a program, open a file, connect to the network, or listen on it.
#[test]
fn floor_vmm_confined() {
    check("confined", true).unwrap();
    check_ap_boot().unwrap();
}

#[test]
fn the_floor_fails_when_the_process_is_not_confined() {
    let error = check("unconfined", false).unwrap_err();
    for (attempt, outcome) in [
        ("fork", "Ok(())"),
        // The target isn't executable, which only an exec that the kernel
        // tries finds out, with `EACCES`.
        ("exec", "code: 13"),
        ("open", "Ok(())"),
        ("connect", "Ok(())"),
        ("listen", "Ok(())"),
    ] {
        let failure = error
            .lines()
            .find(|line| line.starts_with(&format!("{attempt}: the attempt went through")))
            .unwrap_or_else(|| panic!("{attempt}: {error}"));
        assert!(failure.contains(outcome), "{error}");
    }
    assert!(!error.contains("nothing:"), "{error}");
}

fn exited(code: i32) -> ExitStatus {
    ExitStatus::from_raw(code << 8)
}

#[test]
fn the_judge_passes_a_process_killed_at_the_attempt_on_linux_alone() {
    let killed = ExitStatus::from_raw(SIGSYS);
    let verdict = judge(Attempt::Fork, killed, "attempting fork\n");
    assert_eq!(verdict.is_ok(), cfg!(target_os = "linux"), "{verdict:?}");
}

#[test]
fn the_judge_passes_a_denied_attempt_on_a_mac_alone() {
    let log = "attempting fork\ndenied\nbooted: Ok(())\n";
    let verdict = judge(Attempt::Fork, exited(0), log);
    assert_eq!(verdict.is_ok(), cfg!(target_os = "macos"), "{verdict:?}");
    let stuck = "attempting fork\ndenied\nbooted: Err(\"can't start the VM\")\n";
    let error = judge(Attempt::Fork, exited(0), stuck).unwrap_err();
    assert!(error.contains("went through"), "{error}");
}

#[test]
fn the_judge_fails_a_process_killed_before_the_attempt() {
    let killed = ExitStatus::from_raw(SIGSYS);
    let error = judge(Attempt::Fork, killed, "").unwrap_err();
    assert!(error.contains("before the attempt"), "{error}");
    let error = judge(Attempt::Nothing, killed, "attempting nothing\n").unwrap_err();
    assert!(error.contains("didn't boot"), "{error}");
}

#[test]
fn the_judge_fails_a_call_that_came_back() {
    let refused = "attempting exec\nwent through: Permission denied\n";
    let error = judge(Attempt::Exec, exited(0), refused).unwrap_err();
    assert!(error.contains("went through"), "{error}");
    let killed_later = ExitStatus::from_raw(SIGSYS);
    let opened = "attempting open\nwent through: Ok(())\n";
    let error = judge(Attempt::Open, killed_later, opened).unwrap_err();
    assert!(error.contains("went through"), "{error}");
}

#[test]
fn the_judge_fails_an_exec_that_replaced_the_process() {
    let error = judge(Attempt::Exec, exited(0), "attempting exec\n").unwrap_err();
    assert!(error.contains("went through"), "{error}");
}
