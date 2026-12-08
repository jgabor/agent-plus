//! A static `/init` for `t1`'s compositor check. It reports ready, reads one
//! request, and then starts the compositor, which the kernel command line
//! names, and `/window-client`, with the arguments after the first of the
//! request's, when it is a run. The compositor gets [`SOCKET`], bound by
//! this init, as its standard input.
//!
//! The client's stdout, and both programs' stderr, go to the host as they
//! come. The command ends when the client has closed its stdout and either
//! stopped itself, which it does once it's done, keeping its window, or
//! ended. Its status is 0 if the client stopped, and the client's own if it
//! ended. If the compositor ends first, the init says so on stderr, and ends
//! the client.

#![cfg_attr(
    not(target_os = "linux"),
    expect(dead_code, unused_imports, reason = "only the Linux guest runs this")
)]

use guest::linux::{self, Linux, connect_to_host, terminate};
use guest::protocol::{MAX_OUTPUT, PORT, ToGuest, ToHost};
use guest::{Channel, Event};
use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Read};
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixListener;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};

/// Where clients find the compositor: in `XDG_RUNTIME_DIR`, under the name
/// `WAYLAND_DISPLAY` gives.
const RUNTIME_DIR: &str = "/tmp";
const DISPLAY: &str = "wayland-0";
const SOCKET: &str = "/tmp/wayland-0";

/// The connection to the host, which each thread writes whole frames to.
type Host = Arc<Mutex<File>>;

struct Desktop;

impl Channel for Desktop {
    fn next_event(&mut self) -> io::Result<Event> {
        let mut connection = connect_to_host(PORT)?;
        let failed = |error| io::Error::other(format!("{error:?}"));
        ToHost::Ready(b"desktop".to_vec())
            .write(&mut connection)
            .map_err(failed)?;
        let args = match ToGuest::read(&mut connection).map_err(failed)? {
            Some(ToGuest::Run { argv }) => argv.into_iter().skip(1).collect(),
            _ => Vec::new(),
        };
        let host = Arc::new(Mutex::new(connection.try_clone()?));
        let status = run(&host, &args).unwrap_or_else(|error| {
            send(
                &host,
                &ToHost::Stderr(format!("compositor-init: {error}\n").into_bytes()),
            );
            1
        });
        send(&host, &ToHost::Exited(status));
        // Waits for the host to hang up, so that nothing sent is lost to the
        // power-off.
        let mut buffer = [0; 4096];
        while matches!(connection.read(&mut buffer), Ok(len) if len > 0) {}
        Ok(Event::PowerOff)
    }
}

/// Runs the compositor and the client, with `args`, until the client is
/// done, and returns 0 if the client stopped itself, or else the status it
/// ended with.
fn run(host: &Host, args: &[Vec<u8>]) -> io::Result<u8> {
    let path = linux::compositor()?.ok_or_else(|| io::Error::other("no compositor"))?;
    let socket = UnixListener::bind(SOCKET)?;
    let mut compositor = Command::new(path)
        .stdin(OwnedFd::from(socket))
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut client = Command::new("/window-client")
        .args(args.iter().map(|arg| OsStr::from_bytes(arg)))
        .env("XDG_RUNTIME_DIR", RUNTIME_DIR)
        .env("WAYLAND_DISPLAY", DISPLAY)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    relay(host, compositor.stderr.take(), ToHost::Stderr);
    relay(host, client.stderr.take(), ToHost::Stderr);
    let said = relay(host, client.stdout.take(), ToHost::Stdout);
    let (watcher, client_pid) = (Arc::clone(host), client.id());
    thread::spawn(move || {
        let ended = compositor.wait();
        let line = format!("compositor-init: the compositor ended: {ended:?}\n");
        send(&watcher, &ToHost::Stderr(line.into_bytes()));
        let _ = terminate(client_pid);
    });
    // Every line the client wrote is sent before the status.
    let _ = said.join();
    let status = stopped_or_ended(client.id())?;
    Ok(if libc::WIFSTOPPED(status) {
        0
    } else if libc::WIFEXITED(status) {
        u8::try_from(libc::WEXITSTATUS(status)).unwrap_or(1)
    } else {
        1
    })
}

/// Waits until the process `pid` stops or ends, and returns its wait status.
fn stopped_or_ended(pid: u32) -> io::Result<libc::c_int> {
    let pid = libc::pid_t::try_from(pid).map_err(io::Error::other)?;
    let mut status = 0;
    loop {
        // SAFETY: `status` is a live `c_int` that `waitpid` writes.
        if unsafe { libc::waitpid(pid, &raw mut status, libc::WUNTRACED) } == pid {
            return Ok(status);
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

/// Sends what `pipe` gives to the host, as `frame`s, until it ends.
fn relay(
    host: &Host,
    pipe: Option<impl Read + Send + 'static>,
    frame: fn(Vec<u8>) -> ToHost,
) -> JoinHandle<()> {
    let host = Arc::clone(host);
    thread::spawn(move || {
        let Some(mut pipe) = pipe else {
            return;
        };
        let mut buffer = vec![0; MAX_OUTPUT];
        while let Ok(len @ 1..) = pipe.read(&mut buffer) {
            send(&host, &frame(buffer[..len].to_vec()));
        }
    })
}

/// Sends one frame. A frame the host doesn't take is the host's to report.
fn send(host: &Host, frame: &ToHost) {
    let mut host = host.lock().unwrap_or_else(PoisonError::into_inner);
    let _ = frame.write(&mut *host);
}

/// This runs only in the Linux guest.
#[cfg(target_os = "macos")]
fn main() {}

#[cfg(target_os = "linux")]
fn main() {
    let _ = guest::run(&mut Linux, &mut Desktop);
}
