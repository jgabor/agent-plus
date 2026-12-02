//! The compositor in the guest. It serves clients on the listening socket
//! it is given as its standard input, as inetd gives one, so whatever
//! starts it owns the socket. It draws on the guest's display, and takes
//! the guest's keyboard and pointer.

#[cfg(target_os = "linux")]
fn main() -> std::process::ExitCode {
    use compositor::{Devices, Socket};
    use std::io;
    use std::os::fd::AsFd;
    use std::os::unix::net::UnixListener;
    use std::path::Path;

    let served = io::stdin().as_fd().try_clone_to_owned().and_then(|socket| {
        let devices = Devices::open(Path::new("/dev/dri/card0"), Path::new("/dev/input"))?;
        Socket::from(UnixListener::from(socket)).serve_on(devices)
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
