//! The compositor in the guest. It serves clients on the listening socket
//! it is given as its standard input, as inetd gives one, so whatever
//! starts it owns the socket. It binds the accessibility bus beside it.
//! When its standard output is a socket, that is a client's connection,
//! which whatever started it accepted, and which it serves first. When
//! descriptor [`X11_SOCKET_FD`] is a socket, that is X11's, which it gives
//! XWayland. It takes each from its place, and leaves `/dev/null` there, so
//! that it holds no second copy, and no child inherits one. It draws on the
//! guest's display, and takes the guest's keyboard and pointer.
//!
//! Run as [`guest::agent::XWAYLAND`], it runs XWayland, as [`compositor::exec_xwayland`]
//! says.

#[cfg(target_os = "linux")]
fn main() -> std::process::ExitCode {
    use compositor::{Devices, Socket};
    use guest::agent::{X11_SOCKET_FD, XWAYLAND};
    use std::ffi::OsStr;
    use std::fs::File;
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::os::unix::fs::FileTypeExt;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::Path;

    /// The descriptor `fd`, moved to a slot of its own, with `null` in its
    /// place, if it is a socket.
    fn socket_at(fd: RawFd, null: &File) -> io::Result<Option<OwnedFd>> {
        let taken = File::from(take(fd, null)?);
        Ok(taken
            .metadata()?
            .file_type()
            .is_socket()
            .then(|| taken.into()))
    }

    /// The descriptor `fd`, moved to a slot of its own, with `null` in its
    /// place.
    fn take(fd: RawFd, null: &File) -> io::Result<OwnedFd> {
        // SAFETY: these calls take no pointer, and the new descriptor is
        // owned here alone. Nothing owns `fd` as an `OwnedFd`, because std's
        // standard streams only borrow it, and no other thread runs yet.
        unsafe {
            let taken = libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 3);
            if taken < 0 {
                return Err(io::Error::last_os_error());
            }
            let taken = OwnedFd::from_raw_fd(taken);
            if libc::dup2(null.as_raw_fd(), fd) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(taken)
        }
    }

    let mut args = std::env::args_os();
    if args.next().as_deref() == Some(OsStr::new(XWAYLAND)) {
        let error = compositor::exec_xwayland(args);
        eprintln!("compositor: can't run XWayland: {error}");
        return std::process::ExitCode::FAILURE;
    }
    let served = File::options()
        .read(true)
        .write(true)
        .open("/dev/null")
        .and_then(|null| {
            // Before the others, which would take its slot if it were free,
            // as `null` does then.
            let x11 = socket_at(X11_SOCKET_FD, &null)?.map(UnixListener::from);
            let socket = take(0, &null)?;
            let first = socket_at(1, &null)?.map(UnixStream::from);
            let devices = Devices::open(Path::new("/dev/dri/card0"), Path::new("/dev/input"))?;
            Socket::try_from(UnixListener::from(socket))?.serve_on(devices, first, x11)
        });
    match served {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("compositor: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}

/// Smithay builds only on Linux, and the guest is Linux.
#[cfg(not(target_os = "linux"))]
fn main() {}
