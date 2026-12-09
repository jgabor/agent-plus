//! The `ap` program.

#![deny(
    clippy::print_stdout,
    clippy::print_stderr,
    clippy::disallowed_methods,
    reason = "write through `ap::output`, which escapes what a source, an agent, or a remote chose"
)]

use std::io;
use std::net::{Ipv4Addr, TcpListener};
#[cfg(target_os = "macos")]
use std::os::fd::{FromRawFd, OwnedFd};

pub mod adapter;
pub mod add;
pub mod approval;
pub mod boot;
pub mod fetch;
pub mod filter;
pub mod gitignore;
pub mod lock;
pub mod network;
pub mod output;
pub mod paths;
pub mod pending;
pub mod runs;
pub mod source;
pub mod store;
pub mod unified;
#[cfg(target_os = "linux")]
pub mod window;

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

/// A running guest. The real implementation is the VMM, and lanes that need
/// a guest before it exists build against `fake-vm`.
pub trait Vm {
    /// Runs a command in the guest, and returns its exit code.
    fn run(&mut self, command: &[&str]) -> io::Result<i32>;
}

#[cfg(test)]
mod tests {
    /// A print outside [`crate::output`], or a call for standard output or
    /// standard error, fails the gate's lint step. So does each expectation
    /// here, if its lint stops refusing what it marks.
    #[test]
    #[expect(
        clippy::print_stdout,
        clippy::print_stderr,
        clippy::disallowed_methods,
        reason = "shows that the lints refuse a print outside `ap::output`"
    )]
    fn the_lints_refuse_a_print_outside_the_output_module() {
        println!();
        eprintln!();
        let _ = (std::io::stdout(), std::io::stderr());
    }
}
