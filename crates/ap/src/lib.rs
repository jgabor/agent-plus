//! The `ap` program.
//!
//! Its tests read `crates/ap/Cargo.toml`.

#![deny(
    clippy::print_stdout,
    clippy::print_stderr,
    reason = "write through `ap::output`, which escapes what a source, an agent, or a remote chose"
)]

use std::io;
use std::mem::MaybeUninit;
use std::net::{Ipv4Addr, TcpListener};
#[cfg(target_os = "macos")]
use std::os::fd::{FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;

pub mod adapter;
pub mod add;
pub mod app;
pub mod approval;
pub mod boot;
pub mod damage;
pub mod export;
pub mod fetch;
pub mod filter;
pub mod gitignore;
pub mod lock;
pub mod network;
pub mod output;
pub mod paths;
pub mod pending;
pub mod runs;
pub mod seal;
pub mod session;
pub mod source;
pub mod store;
pub mod targz;
pub mod terminal;
pub mod unified;
#[cfg(target_os = "linux")]
pub mod window;

/// The version string that `ap --version` prints and compatibility diagnostics
/// name.
pub const VERSION: &str = concat!("ap ", env!("CARGO_PKG_VERSION"));

/// Formats a line-scoped diagnostic (`<shown>:<line>: <message>`), with
/// `message` as [`agentfile::printable`] escapes it.
pub fn diagnostic_at(
    shown: impl std::fmt::Display,
    line: usize,
    message: impl std::fmt::Display,
) -> String {
    let message = agentfile::printable(&message.to_string());
    format!("{shown}:{line}: {message}")
}

/// Formats an [`agentfile::Error`] message for `ap`, appending a versioned
/// hint when a later `ap` may support what was refused.
pub fn agentfile_message(error: &agentfile::Error) -> String {
    let subject = match error.kind {
        agentfile::ErrorKind::UnknownInstruction => Some("this instruction"),
        agentfile::ErrorKind::ReservedFlag => Some("this flag"),
        agentfile::ErrorKind::Other => None,
    };
    with_newer_hint(&error.message, subject)
}

/// Formats an [`agentfile::Error`] at `shown` (`<path>:<line>: <message>`),
/// escaping what the source chose and appending the versioned hint when a
/// later `ap` may support it.
pub fn format_agentfile_error(shown: impl std::fmt::Display, error: &agentfile::Error) -> String {
    diagnostic_at(shown, error.line, agentfile_message(error))
}

/// Appends `ap`'s version and upgrade hint when `subject` names what a later
/// `ap` may support.
pub(crate) fn with_newer_hint(message: &str, subject: Option<&str>) -> String {
    let Some(subject) = subject else {
        return message.to_string();
    };
    let message = message.strip_suffix('.').unwrap_or(message);
    format!("{message}. This is {VERSION}; a later `ap` may support {subject}")
}

/// Has `command` start with no signal blocked, for a program of your host's.
/// `ap run`, `ap acp`, and `ap api` block the signals that end them, so that
/// one thread takes each, and a program that they start would inherit that.
pub fn unblock_signals(command: &mut Command) -> &mut Command {
    // SAFETY: both calls are async-signal-safe, and take only a set that
    // `sigemptyset` initialized.
    unsafe {
        command.pre_exec(|| {
            let mut none = MaybeUninit::uninit();
            libc::sigemptyset(none.as_mut_ptr());
            match libc::pthread_sigmask(libc::SIG_SETMASK, none.as_ptr(), std::ptr::null_mut()) {
                0 => Ok(()),
                error => Err(io::Error::from_raw_os_error(error)),
            }
        })
    }
}

/// Binds `port` on your host's `127.0.0.1` and listens on it, for a `PORT`
/// line or a sign-in callback. A port that another program holds there, or
/// on every address, fails with [`io::ErrorKind::AddrInUse`].
pub fn listen_on_loopback(port: u16) -> io::Result<TcpListener> {
    // With the `SO_REUSEADDR` that `bind` sets, macOS lets `127.0.0.1`
    // share a port that your own user holds on every address, where Linux
    // refuses it. A socket bound to every address while `bind` runs is
    // refused that port. Dropping the option would refuse it as well, but
    // also a port that a closed connection still waits on.
    #[cfg(target_os = "macos")]
    let _every = match bind_only(Ipv4Addr::UNSPECIFIED, port, true) {
        // Every address lets your user bind a port below 1024 that
        // `127.0.0.1` doesn't, and Linux refuses that first. Without the
        // option, `127.0.0.1` says so too, and otherwise refuses the port
        // as taken, before the socket can take a connection.
        Err(taken) if taken.kind() == io::ErrorKind::AddrInUse => {
            let alone = bind_only(Ipv4Addr::LOCALHOST, port, false);
            return Err(alone.err().unwrap_or(taken));
        }
        every => every?,
    };
    TcpListener::bind((Ipv4Addr::LOCALHOST, port))
}

/// A socket bound to `port` on `address`, which never listens, so it takes
/// no connection. With `reuse`, it sets `SO_REUSEADDR`, as
/// [`TcpListener::bind`] does.
#[cfg(target_os = "macos")]
fn bind_only(address: Ipv4Addr, port: u16, reuse: bool) -> io::Result<OwnedFd> {
    // SAFETY: a plain call, whose result is checked.
    let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is new, and nothing else owns it.
    let socket = unsafe { OwnedFd::from_raw_fd(fd) };
    // macOS has no `SOCK_CLOEXEC`, so a process that starts before this
    // line can inherit the socket, as with `bind`.
    // SAFETY: a plain call on `fd`, whose result is checked.
    if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let on = libc::c_int::from(reuse);
    let size = size_of::<libc::c_int>() as libc::socklen_t;
    // SAFETY: `on` holds `size` bytes.
    let set = unsafe {
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_REUSEADDR,
            (&raw const on).cast(),
            size,
        )
    };
    if set != 0 {
        return Err(io::Error::last_os_error());
    }
    let address = libc::sockaddr_in {
        sin_len: size_of::<libc::sockaddr_in>() as u8,
        sin_family: libc::AF_INET as libc::sa_family_t,
        sin_port: port.to_be(),
        sin_addr: libc::in_addr {
            s_addr: u32::from(address).to_be(),
        },
        sin_zero: [0; 8],
    };
    let size = size_of::<libc::sockaddr_in>() as libc::socklen_t;
    // SAFETY: `address` holds `size` bytes of a socket address.
    if unsafe { libc::bind(fd, (&raw const address).cast(), size) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(socket)
}

/// What a call that only Linux has fails with on macOS, where `ap` doesn't
/// run yet.
#[cfg(target_os = "macos")]
pub fn not_on_macos() -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, "ap doesn't run on macOS yet")
}

/// The program that this process runs, to start again as another of the run's
/// processes. On Linux, it is the same program even once an update has
/// replaced its file.
#[cfg(target_os = "linux")]
pub fn own_program() -> io::Result<PathBuf> {
    Ok("/proc/self/exe".into())
}

/// The program that this process runs, to start again as another of the run's
/// processes.
#[cfg(target_os = "macos")]
pub fn own_program() -> io::Result<PathBuf> {
    std::env::current_exe()
}

/// A running guest. The real implementation is the VMM, and lanes that need
/// a guest before it exists build against `fake-vm`.
pub trait Vm {
    /// Runs a command in the guest, and returns its exit code.
    fn run(&mut self, command: &[&str]) -> io::Result<i32>;
}

/// Asserts that `git` ends by `SIGTERM` when it starts on a thread that
/// blocks it, as each of a session's threads does.
#[cfg(test)]
fn assert_ends_by_a_signal(mut git: Command) {
    // The alias runs in a shell, which inherits what git blocks, and takes
    // the signal before `kill` returns.
    git.args(["-c", "alias.ends=!kill -TERM $$; echo went on", "ends"]);
    // A thread of its own, so that no other test's thread keeps the block.
    let ran = std::thread::spawn(move || {
        let mut term = MaybeUninit::uninit();
        // SAFETY: `sigemptyset` initializes the set before it is used, and
        // the old mask isn't asked for.
        unsafe {
            libc::sigemptyset(term.as_mut_ptr());
            libc::sigaddset(term.as_mut_ptr(), libc::SIGTERM);
            libc::pthread_sigmask(libc::SIG_BLOCK, term.as_ptr(), std::ptr::null_mut());
        }
        git.output().unwrap()
    });
    let output = ran.join().unwrap();
    assert_eq!(output.stdout, b"", "{output:?}");
    // Git gives the status that a shell gives for a command a signal ended.
    assert_eq!(
        output.status.code(),
        Some(128 + libc::SIGTERM),
        "{output:?}"
    );
}
