//! What the tests that talk to the compositor share. Each test crate uses
//! only some of it.

#![allow(dead_code, reason = "each test binary uses only some of this module")]

use compositor::{Headless, Socket};
use std::collections::BTreeSet;
use std::net::Shutdown;
use std::ops::Deref;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::symlink;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::{fs, io, process};

/// The name of the compositor's socket in its directory.
pub const SOCKET: &str = "wayland-0";

/// An empty directory, reached through a short link, because a socket
/// address holds about 104 bytes, fewer than a deep checkout's target
/// directory needs.
pub struct Directory {
    path: PathBuf,
    /// The short way to the directory.
    pub link: PathBuf,
}

impl Directory {
    pub fn new(name: &str) -> Self {
        let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        let link = PathBuf::from(format!("/tmp/{name}-{}", process::id()));
        let _ = fs::remove_file(&link);
        symlink(&path, &link).unwrap();
        Self { path, link }
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.link);
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// The compositor, serving clients on [`SOCKET`] in a directory of its own.
pub struct Compositor {
    pub directory: Directory,
    headless: Headless,
}

impl Compositor {
    /// Starts the compositor, which takes clients once this returns.
    pub fn start(name: &str) -> Self {
        let directory = Directory::new(name);
        let socket = Socket::bind(&directory.link.join(SOCKET)).unwrap();
        Self {
            directory,
            headless: Headless::serve(socket),
        }
    }

    /// Stops the compositor, and checks that it stopped without an error.
    pub fn stop(self) {
        self.headless.stop().unwrap();
    }
}

impl Deref for Compositor {
    type Target = Headless;

    fn deref(&self) -> &Headless {
        &self.headless
    }
}

/// Globals that our compositor doesn't have, through which a client asks
/// for a title bar, or reads or writes a selection, by interface and
/// version.
pub const OFFERED: [(&str, u32); 7] = [
    ("zxdg_decoration_manager_v1", 1),
    ("org_kde_kwin_server_decoration_manager", 1),
    ("wl_data_device_manager", 3),
    ("zwp_primary_selection_device_manager_v1", 1),
    ("gtk_primary_selection_device_manager", 1),
    ("zwlr_data_control_manager_v1", 2),
    ("ext_data_control_manager_v1", 1),
];

/// Stands between clients and the compositor, on a socket of its own in
/// the compositor's directory, and passes on what each side says as it is.
/// It offers each client the globals in [`OFFERED`] too, beside the
/// compositor's own, and notes the interface of each global a client binds.
pub struct Offering {
    listener: UnixListener,
    accepting: JoinHandle<Vec<JoinHandle<()>>>,
    bound: Arc<Mutex<Vec<String>>>,
}

impl Offering {
    /// Takes clients on the socket `name` beside `compositor`'s.
    pub fn start(compositor: &Compositor, name: &str) -> Self {
        let directory = &compositor.directory.link;
        let listener = UnixListener::bind(directory.join(name)).unwrap();
        let socket = directory.join(SOCKET);
        let bound = Arc::new(Mutex::new(Vec::new()));
        let accepting = {
            let (listener, bound) = (listener.try_clone().unwrap(), Arc::clone(&bound));
            thread::spawn(move || {
                let mut passing = Vec::new();
                // Shutting the socket down ends the wait with an error.
                while let Ok((client, _)) = listener.accept() {
                    let compositor = UnixStream::connect(&socket).unwrap();
                    passing.extend(pass(client, compositor, &bound));
                }
                passing
            })
        };
        Self {
            listener,
            accepting,
            bound,
        }
    }

    /// Stops taking clients, waits for each one's connection to end, and
    /// returns the interfaces they bound.
    pub fn stop(self) -> BTreeSet<String> {
        // SAFETY: this takes no pointer, and the socket is open.
        unsafe { libc::shutdown(self.listener.as_raw_fd(), libc::SHUT_RDWR) };
        for passing in self.accepting.join().unwrap() {
            passing.join().unwrap();
        }
        let bound = self.bound.lock().unwrap_or_else(PoisonError::into_inner);
        bound.iter().cloned().collect()
    }
}

/// Passes on what `client` and `compositor` say to each other, each way on
/// a thread of its own, until each side hangs up.
fn pass(
    client: UnixStream,
    compositor: UnixStream,
    bound: &Arc<Mutex<Vec<String>>>,
) -> [JoinHandle<()>; 2] {
    let to_client = Arc::new(Mutex::new(client.try_clone().unwrap()));
    let to_compositor = Arc::new(Mutex::new(compositor.try_clone().unwrap()));
    let asked = {
        let (to_client, bound) = (Arc::clone(&to_client), Arc::clone(bound));
        let mut registries = BTreeSet::new();
        thread::spawn(move || {
            pass_on(&client, &to_compositor, |message| {
                asked(message, &mut registries, &to_client, &bound);
            });
        })
    };
    let told = thread::spawn(move || pass_on(&compositor, &to_client, |_| {}));
    [asked, told]
}

/// Looks at a message from a client before it goes on: offers a new
/// registry the globals in [`OFFERED`], and notes what a registry binds.
fn asked(
    message: &[u8],
    registries: &mut BTreeSet<u32>,
    to_client: &Mutex<UnixStream>,
    bound: &Mutex<Vec<String>>,
) {
    let word = |at: usize| u32::from_ne_bytes(message[at..at + 4].try_into().unwrap());
    let (object, opcode) = (word(0), word(4) & 0xffff);
    // `wl_display.get_registry`, whose answer the compositor can't have
    // sent yet, because the request hasn't gone on.
    if object == 1 && opcode == 1 {
        let registry = word(8);
        registries.insert(registry);
        let mut globals = Vec::new();
        // Names from the top, which the compositor's, from 1 up, don't reach.
        let names = (0..).map(|below| u32::MAX - below);
        for (name, (interface, version)) in names.zip(OFFERED) {
            let mut arguments = name.to_ne_bytes().to_vec();
            let length = interface.len() + 1;
            arguments.extend((length as u32).to_ne_bytes());
            arguments.extend(interface.as_bytes());
            arguments.resize(arguments.len() + length.next_multiple_of(4) - length + 1, 0);
            arguments.extend(version.to_ne_bytes());
            // `wl_registry.global`.
            globals.extend(registry.to_ne_bytes());
            globals.extend(((8 + arguments.len() as u32) << 16).to_ne_bytes());
            globals.extend(arguments);
        }
        send(&to_client.lock().unwrap(), &globals, Vec::new()).unwrap();
    }
    // `wl_registry.bind`, with the name, the interface, its version, and
    // the new ID.
    if registries.contains(&object) && opcode == 0 {
        let length = word(12) as usize;
        let interface = String::from_utf8_lossy(&message[16..16 + length - 1]);
        bound.lock().unwrap().push(interface.into_owned());
    }
}

/// Passes on each whole message from `from` to `to`, with the descriptors
/// that came with it or before it, once `look` has looked at it, until
/// `from` hangs up, and then hangs up on `to`.
fn pass_on(from: &UnixStream, to: &Mutex<UnixStream>, mut look: impl FnMut(&[u8])) {
    let (mut bytes, mut fds) = (Vec::new(), Vec::new());
    while receive(from, &mut bytes, &mut fds) {
        let mut whole = 0;
        // Each message starts with its object, then its size in the high
        // half of a word.
        while let Some(size) = bytes.get(whole + 4..whole + 8) {
            let size = (u32::from_ne_bytes(size.try_into().unwrap()) >> 16) as usize;
            assert!(size >= 8, "a message of {size} bytes");
            if bytes.len() < whole + size {
                break;
            }
            look(&bytes[whole..whole + size]);
            whole += size;
        }
        if whole > 0 {
            let to = to.lock().unwrap();
            if send(&to, &bytes[..whole], std::mem::take(&mut fds)).is_err() {
                break;
            }
            bytes.drain(..whole);
        }
    }
    let _ = to.lock().unwrap().shutdown(Shutdown::Write);
}

/// The most descriptors one message carries, as libwayland has it.
const MAX_FDS: usize = 28;

/// Reads what `from` says into `bytes`, and the descriptors that came with
/// it into `fds`, and says whether it said anything.
fn receive(from: &UnixStream, bytes: &mut Vec<u8>, fds: &mut Vec<OwnedFd>) -> bool {
    let mut read = [0u8; 4096];
    let mut iov = libc::iovec {
        iov_base: read.as_mut_ptr().cast(),
        iov_len: read.len(),
    };
    // Room for a `struct cmsghdr` and the descriptors, aligned as one.
    let mut control = [0u64; 2 + MAX_FDS / 2];
    // SAFETY: an all-zero `struct msghdr` names nothing.
    let mut message: libc::msghdr = unsafe { std::mem::zeroed() };
    message.msg_iov = &raw mut iov;
    message.msg_iovlen = 1;
    message.msg_control = control.as_mut_ptr().cast();
    message.msg_controllen = size_of_val(&control) as _;
    // SAFETY: `message` and everything it points to outlive the call.
    let length =
        again(|| unsafe { libc::recvmsg(from.as_raw_fd(), &mut message, libc::MSG_CMSG_CLOEXEC) });
    let Ok(length @ 1..) = usize::try_from(length) else {
        return false;
    };
    assert_eq!(message.msg_flags & libc::MSG_CTRUNC, 0, "descriptors lost");
    bytes.extend(&read[..length]);
    // SAFETY: the kernel filled `control` as far as `msg_controllen` says,
    // and these macros walk only that.
    unsafe {
        let mut header = libc::CMSG_FIRSTHDR(&message);
        while !header.is_null() {
            if (*header).cmsg_level == libc::SOL_SOCKET && (*header).cmsg_type == libc::SCM_RIGHTS {
                let data = libc::CMSG_DATA(header).cast::<RawFd>();
                let room = (*header).cmsg_len as usize - libc::CMSG_LEN(0) as usize;
                for at in 0..room / size_of::<RawFd>() {
                    // SAFETY: the kernel made this descriptor for this
                    // process, and nothing else owns it.
                    fds.push(OwnedFd::from_raw_fd(data.add(at).read_unaligned()));
                }
            }
            header = libc::CMSG_NXTHDR(&message, header);
        }
    }
    true
}

/// Writes all of `bytes` to `to`, with `fds` alongside the first of them.
fn send(to: &UnixStream, mut bytes: &[u8], mut fds: Vec<OwnedFd>) -> io::Result<()> {
    while !bytes.is_empty() {
        let mut iov = libc::iovec {
            iov_base: bytes.as_ptr().cast_mut().cast(),
            iov_len: bytes.len(),
        };
        let mut control = vec![0u64; 2 + fds.len().div_ceil(2)];
        // SAFETY: an all-zero `struct msghdr` names nothing.
        let mut message: libc::msghdr = unsafe { std::mem::zeroed() };
        message.msg_iov = &raw mut iov;
        message.msg_iovlen = 1;
        if !fds.is_empty() {
            let size = (fds.len() * size_of::<RawFd>()) as u32;
            message.msg_control = control.as_mut_ptr().cast();
            // SAFETY: `control` has room for the header and the
            // descriptors, and these macros only compute where they go.
            unsafe {
                message.msg_controllen = libc::CMSG_SPACE(size) as _;
                let header = libc::CMSG_FIRSTHDR(&message);
                (*header).cmsg_level = libc::SOL_SOCKET;
                (*header).cmsg_type = libc::SCM_RIGHTS;
                (*header).cmsg_len = libc::CMSG_LEN(size) as _;
                let data = libc::CMSG_DATA(header).cast::<RawFd>();
                for (at, fd) in fds.iter().enumerate() {
                    data.add(at).write_unaligned(fd.as_raw_fd());
                }
            }
        }
        // SAFETY: `message` and everything it points to outlive the call.
        let sent = again(|| unsafe { libc::sendmsg(to.as_raw_fd(), &message, libc::MSG_NOSIGNAL) });
        let sent = usize::try_from(sent).map_err(|_| io::Error::last_os_error())?;
        // The descriptors went with the first bytes, and close here.
        fds.clear();
        bytes = &bytes[sent..];
    }
    Ok(())
}

/// Makes `call` again while a signal interrupts it.
fn again(mut call: impl FnMut() -> isize) -> isize {
    loop {
        let result = call();
        if result >= 0 || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            return result;
        }
    }
}
