//! A static `/init` for `t1`'s compositor check. It reports ready, reads one
//! request, and then starts the compositor and `/window-client`, from the
//! files beside it:
//!
//! - `/desktop/ld.so`, the dynamic loader the compositor was linked for.
//! - `/desktop/lib/`, each library the compositor needs, by the name it
//!   asks for.
//! - `/desktop/compositor`, which gets [`SOCKET`], bound by this init, as
//!   its standard input.
//! - `/desktop/xkb/`, the keymaps that libxkbcommon reads.
//!
//! The client's stdout, and both programs' stderr, go to the host as they
//! come. The command ends when the client closes its stdout, which it does
//! once it's done, keeping its window. Its status is 0 if the client still
//! runs then, and the client's own if it ended. If the compositor ends
//! first, the init says so on stderr, and ends the client.

#![cfg_attr(
    not(target_os = "linux"),
    expect(dead_code, unused_imports, reason = "only the Linux guest runs this")
)]

use guest::linux::{Linux, connect_to_host, terminate};
use guest::protocol::{MAX_OUTPUT, PORT, ToGuest, ToHost};
use guest::{Channel, Event};
use std::fs::File;
use std::io::{self, Read};
use std::os::fd::OwnedFd;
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
        ToGuest::read(&mut connection).map_err(failed)?;
        let host = Arc::new(Mutex::new(connection.try_clone()?));
        let status = run(&host).unwrap_or_else(|error| {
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

/// Runs the compositor and the client until the client is done, and returns
/// 0 if the client still runs then, or else the status it ended with.
fn run(host: &Host) -> io::Result<u8> {
    let socket = UnixListener::bind(SOCKET)?;
    let mut compositor = Command::new("/desktop/ld.so")
        .args(["--library-path", "/desktop/lib", "/desktop/compositor"])
        .env("XKB_CONFIG_ROOT", "/desktop/xkb")
        .stdin(OwnedFd::from(socket))
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut client = Command::new("/window-client")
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
    // The client closes its stdout once it's done, and keeps its window, so
    // that the screen still shows it when the host reads it.
    let _ = said.join();
    Ok(match client.try_wait()? {
        None => 0,
        Some(status) => status
            .code()
            .and_then(|code| u8::try_from(code).ok())
            .unwrap_or(1),
    })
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
