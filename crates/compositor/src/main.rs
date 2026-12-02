//! The compositor in the guest. It serves clients on the listening socket
//! it is given as its standard input, as inetd gives one, so whatever
//! starts it owns the socket. When its standard output is a socket, that is
//! a client's connection, which whatever started it accepted, and which it
//! serves first. It draws on the guest's display, and takes the guest's
//! keyboard and pointer.

#[cfg(target_os = "linux")]
fn main() -> std::process::ExitCode {
    use compositor::{Devices, Socket};
    use std::fs::File;
    use std::io;
    use std::os::fd::AsFd;
    use std::os::unix::fs::FileTypeExt;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::Path;

    let served = io::stdin().as_fd().try_clone_to_owned().and_then(|socket| {
        let first = File::from(io::stdout().as_fd().try_clone_to_owned()?);
        let first = match first.metadata()?.file_type().is_socket() {
            true => Some(UnixStream::from(std::os::fd::OwnedFd::from(first))),
            false => None,
        };
        let devices = Devices::open(Path::new("/dev/dri/card0"), Path::new("/dev/input"))?;
        Socket::from(UnixListener::from(socket)).serve_on(devices, first)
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
