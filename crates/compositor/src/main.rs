//! The compositor in the guest. It serves clients on the listening socket
//! it is given as its standard input, as inetd gives one, so whatever
//! starts it owns the socket. It binds the accessibility bus beside it. When its standard output is a socket, that is
//! a client's connection, which whatever started it accepted, and which it
//! serves first. It takes both from their places, and leaves `/dev/null`
//! there, so that it holds no second copy, and no child inherits one. It
//! draws on the guest's display, and takes the guest's keyboard and
//! pointer.

#[cfg(target_os = "linux")]
fn main() -> std::process::ExitCode {
    use compositor::{Devices, Socket};
    use std::fs::File;
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::os::unix::fs::FileTypeExt;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::Path;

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

    let served = File::options()
        .read(true)
        .write(true)
        .open("/dev/null")
        .and_then(|null| {
            let socket = take(0, &null)?;
            let first = File::from(take(1, &null)?);
            let first = match first.metadata()?.file_type().is_socket() {
                true => Some(UnixStream::from(OwnedFd::from(first))),
                false => None,
            };
            let devices = Devices::open(Path::new("/dev/dri/card0"), Path::new("/dev/input"))?;
            Socket::try_from(UnixListener::from(socket))?.serve_on(devices, first)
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
