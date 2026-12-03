//! A static program for `home_overlay`. It runs as root in a real guest,
//! under `ap`'s own init. It mounts an overlay on `/home/agent`, with the
//! image's `/home/agent` below and the first share's upper layer above, as
//! the guest mounts a persisted home. Then it runs the command it was
//! given, and exits with its status.

/// This runs only in the Linux guest.
#[cfg(not(target_os = "linux"))]
fn main() {}

#[cfg(target_os = "linux")]
fn main() {
    use std::env;
    use std::path::Path;
    use std::process::{Command, exit};

    const HOME: &str = "/home/agent";

    let tag = guest::share::tag(0);
    if let Err(error) = guest::linux::mount_overlay_share(&tag, Path::new(HOME)) {
        eprintln!("home-probe: can't mount the home: {error}");
        let _ = Command::new("/bin/dmesg").status();
        exit(125);
    }
    let args: Vec<_> = env::args_os().skip(1).collect();
    let Some((program, args)) = args.split_first() else {
        exit(0);
    };
    let status = Command::new(program).args(args).status();
    exit(status.ok().and_then(|status| status.code()).unwrap_or(126));
}
