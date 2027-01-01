//! `ap stop <run>`, from SPEC.md's `ap stop` section. It connects to the
//! run's socket, which the run's `ap run` serves, and asks it to stop, as
//! [`ap::runs`] says. It returns once `ap run` hangs up, which it does only
//! when it exits, after the run process that holds the VM. A suspended
//! `ap run` can't take the connection, or exit, so `ap stop` resumes it.
//! One in the background of its terminal can be suspended again as soon as
//! it resumes, before it takes the stop, so `ap stop` resumes it every
//! [`runs::RESUME_EVERY`] until it hangs up.

use std::ffi::OsString;
use std::io;
use std::os::fd::AsRawFd;
#[cfg(target_os = "linux")]
use std::os::fd::{FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;

use ap::output;
use ap::runs;
use store::Runs;

/// Reads `ap stop`'s arguments: one run's name. Anything else is bad usage.
pub fn parse(args: &[OsString]) -> Option<String> {
    match args {
        [name] if !name.as_encoded_bytes().starts_with(b"-") => Some(name.to_str()?.to_owned()),
        _ => None,
    }
}

/// Stops the run, and returns the exit status.
pub fn run(name: &str) -> u8 {
    match stop(name) {
        Ok(()) => 0,
        Err(message) => {
            output::eprintln(format_args!("ap: {message}"));
            1
        }
    }
}

fn stop(name: &str) -> Result<(), String> {
    let root = ap::store::default_root(
        std::env::var_os("XDG_DATA_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
    .ok_or("HOME isn't an absolute path, so there's no place for the store")?;
    let runs = Runs::new(&root);
    let missing = || format!("no run is named {name}");
    if !store::valid_run_name(name) || runs.get(name).map_err(|error| error.to_string())?.is_none()
    {
        return Err(missing());
    }
    if !runs.active(name).map_err(|error| error.to_string())? {
        return Ok(());
    }
    // A run that ends first takes its socket with it, and has stopped as
    // asked, so only a run still active after a failure is an error.
    let ask = || -> io::Result<()> {
        let mut stream = runs::connect(&root, name)?;
        let serving = server(&stream);
        runs::send_stop(&mut stream)?;
        runs::hold_resuming(&stream, || resume(serving.as_ref()))
    };
    match ask() {
        Err(error) if runs.active(name).map_err(|error| error.to_string())? => {
            Err(format!("can't reach run {name}: {error}"))
        }
        _ => Ok(()),
    }
}

/// The `ap run` that serves the socket at the other end of `stream`, which
/// the kernel names: its process id, and a pidfd for it where the kernel has
/// them, so that no process that takes its id later is resumed in its
/// place.
#[cfg(target_os = "linux")]
fn server(stream: &UnixStream) -> Option<(libc::pid_t, Option<OwnedFd>)> {
    let mut credentials = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut length = size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: `credentials` and `length` are valid for the call, and
    // `length` is the size of `credentials`.
    let read = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut credentials).cast(),
            &mut length,
        )
    };
    // A listener in another process namespace has no process id here.
    if read != 0 || credentials.pid <= 0 {
        return None;
    }
    // SAFETY: `pidfd_open` takes and returns plain integers.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, credentials.pid, 0) };
    if fd < 0 {
        // One that has exited already has nothing to resume. Otherwise the
        // kernel has no pidfds, and the process id has to do.
        let gone = io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
        return (!gone).then_some((credentials.pid, None));
    }
    // SAFETY: the kernel just returned this descriptor, and nothing else
    // owns it.
    Some((
        credentials.pid,
        Some(unsafe { OwnedFd::from_raw_fd(fd as i32) }),
    ))
}

/// Resumes this `ap run`, in case it is suspended. `SIGCONT` does nothing
/// to one that runs, so a failure here holds back no stop that would reach
/// the run anyway.
#[cfg(target_os = "linux")]
fn resume(serving: Option<&(libc::pid_t, Option<OwnedFd>)>) {
    let Some((pid, pidfd)) = serving else {
        return;
    };
    let Some(pidfd) = pidfd else {
        // SAFETY: `kill` takes and returns plain integers.
        unsafe { libc::kill(*pid, libc::SIGCONT) };
        return;
    };
    // SAFETY: `pidfd_send_signal` takes plain integers, and a null
    // `siginfo_t`, which makes it act as `kill` does.
    unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            pidfd.as_raw_fd(),
            libc::SIGCONT,
            std::ptr::null::<libc::siginfo_t>(),
            0,
        )
    };
}

/// What macOS names one process by, its `audit_token_t`. It holds the
/// process's id and that id's version, so it names no process that takes the
/// id later.
#[cfg(target_os = "macos")]
#[repr(C)]
struct AuditToken([u32; 8]);

#[cfg(target_os = "macos")]
unsafe extern "C" {
    /// Sends `signal` to the process that `token` names, and returns 0, or
    /// the error. macOS has it since 15, the oldest that `ap` runs on.
    fn proc_signal_with_audittoken(token: *mut AuditToken, signal: libc::c_int) -> libc::c_int;
}

/// The `ap run` that serves the socket at the other end of `stream`, which
/// the kernel names.
#[cfg(target_os = "macos")]
fn server(stream: &UnixStream) -> Option<AuditToken> {
    let mut token = AuditToken([0; 8]);
    let mut length = size_of::<AuditToken>() as libc::socklen_t;
    // SAFETY: `token` and `length` are valid for the call, and `length` is
    // the size of `token`.
    let read = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_LOCAL,
            libc::LOCAL_PEERTOKEN,
            (&raw mut token).cast(),
            &mut length,
        )
    };
    (read == 0).then_some(token)
}

/// Resumes this `ap run`, in case it is suspended. `SIGCONT` does nothing
/// to one that runs, so a failure here holds back no stop that would reach
/// the run anyway.
#[cfg(target_os = "macos")]
fn resume(serving: Option<&AuditToken>) {
    if let Some(&AuditToken(token)) = serving {
        // SAFETY: the call reads the token, which outlives it.
        unsafe { proc_signal_with_audittoken(&mut AuditToken(token), libc::SIGCONT) };
    }
}
