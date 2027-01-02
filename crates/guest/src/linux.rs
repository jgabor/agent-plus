//! The real system calls.

use crate::protocol::{MEMORY_PORT, Size, is_reserved};
use crate::{MOUNTS, Mount, System, net, root, share};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{
    CStr, CString, OsStr, OsString, c_char, c_int, c_long, c_short, c_uint, c_ulong, c_void,
};
use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::mem::size_of;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{
    self as unix_fs, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt,
};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use std::{env, fs, mem, ptr, thread};

const WNOHANG: c_int = 1;
/// Has `adjtimex` add a time to the clock, and change nothing else.
const ADJ_SETOFFSET: u32 = 0x100;
const ECHILD: i32 = 10;
const ESRCH: i32 = 3;
/// A restart, which ends the VM. `RB_POWER_OFF` would only halt the CPU,
/// because the kernel has no ACPI, and the host would never find out.
const RB_AUTOBOOT: c_int = 0x0123_4567;
const AF_VSOCK: c_int = 40;
const SOCK_STREAM: c_int = 1;
const HOST_CID: u32 = 2;
const POLLIN: c_short = 1;
const POLLOUT: c_short = 4;
const POLLRDHUP: c_short = 0x2000;
const F_SETFD: c_int = 2;
const FIONREAD: c_ulong = 0x541B;
const FIONBIO: c_ulong = 0x5421;
/// What a [`Watch`] asks the kernel for, and what it can say besides.
const IN_MODIFY: u32 = 0x2;
const IN_CLOSE_NOWRITE: u32 = 0x10;
const IN_MOVED_FROM: u32 = 0x40;
const IN_MOVED_TO: u32 = 0x80;
const IN_CREATE: u32 = 0x100;
const IN_Q_OVERFLOW: u32 = 0x4000;
const IN_ONLYDIR: u32 = 0x0100_0000;
const IN_ISDIR: u32 = 0x4000_0000;
const IN_ONESHOT: u32 = 0x8000_0000;
/// A poll's timeout that never ends.
const FOREVER: c_int = -1;
const MS_RDONLY: c_ulong = 1;
const MS_MOVE: c_ulong = 8192;
const MS_NOSUID: c_ulong = 2;
const MS_NODEV: c_ulong = 4;
const MS_REMOUNT: c_ulong = 32;
const MS_BIND: c_ulong = 4096;
const MNT_DETACH: c_int = 2;
const O_RDWR: c_int = 2;
const O_NOCTTY: c_int = 0o400;
const O_CLOEXEC: c_int = 0o2000000;
const O_PATH: c_int = 0o10000000;
/// Linux's `O_NONBLOCK`.
pub const O_NONBLOCK: c_int = 0o4000;
/// Linux's `ELOOP`, which an open with [`O_NOFOLLOW`] fails with at a
/// symlink.
pub const ELOOP: i32 = 40;
const TIOCSCTTY: c_ulong = 0x540E;
const TIOCSWINSZ: c_ulong = 0x5414;
// _IOW('T', 0x31, int)
const TIOCSPTLCK: c_ulong = 0x4004_5431;
// _IO('T', 0x41)
const TIOCGPTPEER: c_ulong = 0x5441;
const COMMAND_LINE: &str = "/proc/cmdline";
/// Where the kernel lists the guest's memory, a block at a time, and takes a
/// new block's address.
const MEMORY_BLOCKS: &str = "/sys/devices/system/memory";
/// Where the init mounts the tmpfs of the writable layer, on its first root,
/// and in it, where it stacks the layers. Once the stack is the root, nothing
/// in the guest can reach these.
pub const UPPER: &str = "/upper";
const LAYERS: &str = "/upper/layers";
const STACK: &str = "/upper/stack";
/// The options of the tmpfs that holds the writable layer, `/tmp`, and
/// `/dev/shm`.
const WRITABLE: &str = "mode=0755,size=256m";

const AF_INET: c_int = 2;
const AF_INET6: c_int = 10;
const AF_NETLINK: c_int = 16;
const NETLINK_KOBJECT_UEVENT: c_int = 15;
const SOCK_DGRAM: c_int = 2;
const SOCK_CLOEXEC: c_int = 0o2000000;
const SOCK_NONBLOCK: c_int = 0o4000;
/// How long virtio-mem may take to bring the desktop's memory online, and
/// how long one wait on its uevents lasts before re-checking.
const MEMORY_WAIT: Duration = Duration::from_secs(120);
const MEMORY_POLL: c_int = 50;
const SIOCADDRT: c_ulong = 0x890b;
const SIOCGIFFLAGS: c_ulong = 0x8913;
const SIOCSIFFLAGS: c_ulong = 0x8914;
const SIOCSIFADDR: c_ulong = 0x8916;
const SIOCSIFNETMASK: c_ulong = 0x891c;
const SIOCGIFINDEX: c_ulong = 0x8933;
const IFF_UP: c_short = 1;
const RTF_UP: u16 = 1;
const RTF_GATEWAY: u16 = 2;
const RESOLVER: &str = "/etc/resolv.conf";
/// The guest's loopback interface.
const LOOPBACK: &str = "lo";
/// How long the link may take to come up, and how often the init looks.
const LINK_WAIT: Duration = Duration::from_secs(5);
const LINK_POLL: Duration = Duration::from_millis(1);

const AT_FDCWD: c_int = -100;
const RENAME_NOREPLACE: c_uint = 1;
const CLONE_NEWNET: c_long = 0x4000_0000;
const PIDFD_OPEN: c_long = 434;
const PIDFD_GETFD: c_long = 438;

pub use numbers::O_NOFOLLOW;
use numbers::{INOTIFY_ADD_WATCH, INOTIFY_INIT1, RENAMEAT2, SETFSGID, SETFSUID, UNSHARE};

/// The open flag and the system call numbers that differ between x86_64 and
/// arm64, on x86_64.
#[cfg(target_arch = "x86_64")]
mod numbers {
    use std::ffi::{c_int, c_long};

    /// Linux's `O_NOFOLLOW`.
    pub const O_NOFOLLOW: c_int = 0o400000;
    pub const INOTIFY_ADD_WATCH: c_long = 254;
    pub const INOTIFY_INIT1: c_long = 294;
    pub const RENAMEAT2: c_long = 316;
    pub const SETFSGID: c_long = 123;
    pub const SETFSUID: c_long = 122;
    pub const UNSHARE: c_long = 272;
}

/// The same, on arm64.
#[cfg(target_arch = "aarch64")]
mod numbers {
    use std::ffi::{c_int, c_long};

    /// Linux's `O_NOFOLLOW`.
    pub const O_NOFOLLOW: c_int = 0o100000;
    pub const INOTIFY_ADD_WATCH: c_long = 27;
    pub const INOTIFY_INIT1: c_long = 26;
    pub const RENAMEAT2: c_long = 276;
    pub const SETFSGID: c_long = 152;
    pub const SETFSUID: c_long = 151;
    pub const UNSHARE: c_long = 97;
}

/// `struct ifreq`, with its union as bytes.
#[repr(C)]
struct InterfaceRequest {
    name: [u8; 16],
    data: [u8; 24],
}

/// `struct rtentry`, with each `struct sockaddr` as bytes.
#[repr(C)]
struct RouteEntry {
    pad1: c_ulong,
    destination: [u8; 16],
    gateway: [u8; 16],
    mask: [u8; 16],
    flags: u16,
    pad2: c_short,
    pad3: c_ulong,
    pad4: *mut c_void,
    metric: c_short,
    device: *const c_char,
    mtu: c_ulong,
    window: c_ulong,
    irtt: u16,
}

/// `struct in6_ifreq`.
#[repr(C)]
struct Ipv6Request {
    address: [u8; 16],
    prefix: u32,
    index: c_int,
}

/// `struct in6_rtmsg`.
#[repr(C)]
struct Ipv6Route {
    destination: [u8; 16],
    source: [u8; 16],
    gateway: [u8; 16],
    kind: u32,
    destination_len: u16,
    source_len: u16,
    metric: u32,
    info: c_ulong,
    flags: u32,
    index: c_int,
}

/// `struct sockaddr_vm`.
#[repr(C)]
struct VsockAddress {
    family: u16,
    reserved: u16,
    port: u32,
    cid: u32,
    flags: u8,
    zero: [u8; 3],
}

/// `struct sockaddr_nl`.
#[repr(C)]
struct NetlinkAddress {
    family: u16,
    pad: u16,
    pid: u32,
    groups: u32,
}

/// `struct winsize`.
#[repr(C)]
struct WindowSize {
    rows: u16,
    columns: u16,
    x_pixels: u16,
    y_pixels: u16,
}

/// `struct pollfd`.
#[repr(C)]
struct PollFd {
    fd: c_int,
    events: c_short,
    revents: c_short,
}

/// `struct timex`, up to its time, and room for the rest.
#[repr(C)]
#[derive(Default)]
struct Timex {
    modes: u32,
    unused: [c_long; 8],
    seconds: c_long,
    microseconds: c_long,
    rest: [c_long; 15],
}

impl Timex {
    /// Adds `microseconds` to the clock. The kernel takes negative seconds, and
    /// no negative microseconds.
    fn adding(microseconds: i64) -> Self {
        const SECOND: i64 = 1_000_000;
        Self {
            modes: ADJ_SETOFFSET,
            seconds: microseconds.div_euclid(SECOND),
            microseconds: microseconds.rem_euclid(SECOND),
            ..Self::default()
        }
    }
}

unsafe extern "C" {
    fn adjtimex(change: *mut Timex) -> c_int;
    fn poll(fds: *mut PollFd, count: c_ulong, timeout: c_int) -> c_int;
    fn ioctl(fd: c_int, request: c_ulong, ...) -> c_int;
    fn mount(
        source: *const c_char,
        target: *const c_char,
        fstype: *const c_char,
        flags: c_ulong,
        data: *const c_void,
    ) -> c_int;
    fn umount2(target: *const c_char, flags: c_int) -> c_int;
    fn waitpid(pid: c_int, status: *mut c_int, options: c_int) -> c_int;
    fn setsid() -> c_int;
    fn kill(pid: c_int, signal: c_int) -> c_int;
    fn sync();
    fn reboot(command: c_int) -> c_int;
    fn socket(domain: c_int, kind: c_int, protocol: c_int) -> c_int;
    #[link_name = "bind"]
    fn bind_socket(fd: c_int, address: *const c_void, len: u32) -> c_int;
    fn connect(fd: c_int, address: *const VsockAddress, len: u32) -> c_int;
    fn syscall(number: c_long, ...) -> c_long;
    fn open(path: *const c_char, flags: c_int, ...) -> c_int;
    fn fcntl(fd: c_int, command: c_int, ...) -> c_int;
    fn dup2(fd: c_int, target: c_int) -> c_int;
}

/// The running Linux kernel.
pub struct Linux;

impl System for Linux {
    fn mount(&mut self, wanted: &Mount) -> io::Result<()> {
        // The first root's disk has a directory for each mount, but the
        // devtmpfs at `/dev` starts with none for the two inside it.
        match fs::create_dir(path(wanted.target)) {
            Err(error) if error.kind() != io::ErrorKind::AlreadyExists => return Err(error),
            _ => {}
        }
        // SAFETY: every pointer comes from a `CStr` that outlives the call.
        checked(unsafe {
            mount(
                wanted.source.as_ptr(),
                wanted.target.as_ptr(),
                wanted.fstype.as_ptr(),
                wanted.flags,
                wanted.data.as_ptr().cast(),
            )
        })?;
        Ok(())
    }

    fn leave_console(&mut self) -> io::Result<()> {
        // The kernel opened the console as all three streams, so `/dev/null`
        // opens above them.
        let null = OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/null")?;
        for stream in 0..3 {
            inherit_as(null.as_fd(), stream)?;
        }
        Ok(())
    }

    fn stack_layers(&mut self) -> io::Result<()> {
        let command_line = fs::read_to_string(COMMAND_LINE)?;
        let order = root::order(&command_line);
        let devices = root::devices(&order, &disks()?).map_err(|name| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("no disk serves layer {name}"),
            )
        })?;
        // The writable layer ends with the machine, so it lives in memory.
        // `/tmp` and `/dev/shm` live beside it, so they share one limit, and
        // what the agent writes can take only half the machine's memory.
        fs::create_dir_all(UPPER)?;
        mount_with("tmpfs", UPPER, "tmpfs", 0, WRITABLE)?;
        let mut lower = Vec::new();
        for (index, device) in devices.iter().enumerate() {
            let target = format!("{LAYERS}/{index}");
            fs::create_dir_all(&target)?;
            mount_with(&format!("/dev/{device}"), &target, "erofs", MS_RDONLY, "")?;
            lower.push(target);
        }
        // A bare machine keeps its first root, which it can't write to.
        if lower.is_empty() {
            lower.push("/".to_owned());
        }
        let (upper, work) = (format!("{UPPER}/upper"), format!("{UPPER}/work"));
        fs::create_dir(&upper)?;
        fs::create_dir(&work)?;
        for mount in &MOUNTS {
            if let Some(dir) = shared_tmpfs_dir(path(mount.target)) {
                let backing = format!("{UPPER}/{dir}");
                fs::create_dir(&backing)?;
                fs::set_permissions(&backing, fs::Permissions::from_mode(0o1777))?;
            }
        }
        fs::create_dir_all(STACK)?;
        let options = root::overlay_options(&lower, &upper, &work);
        mount_with("overlay", STACK, "overlay", 0, &options)?;
        // Unmount the first root's tmpfs mounts before moving `/dev`, which
        // would carry `/dev/shm` along with it. `/dev/pts` stays mounted under
        // `/dev` and moves into the stack's `/dev/pts` with it.
        for mount in MOUNTS.iter().rev() {
            if shared_tmpfs_dir(path(mount.target)).is_some() {
                // SAFETY: the path is a `&'static CStr`.
                checked(unsafe { umount2(mount.target.as_ptr(), 0) })?;
            }
        }
        for mount in &MOUNTS {
            let target = path(mount.target);
            let shared = match stack_mount(target) {
                StackMount::MovedWithParent => continue,
                StackMount::SharedTmpfs(dir) => Some(dir),
                StackMount::Move => None,
            };
            let moved = Path::new(STACK).join(target.strip_prefix("/").unwrap_or(target));
            match fs::create_dir(&moved) {
                Err(error) if error.kind() != io::ErrorKind::AlreadyExists => return Err(error),
                _ => {}
            }
            if let Some(dir) = shared {
                let source = format!("{UPPER}/{dir}");
                let moved = moved.to_string_lossy();
                mount_with(&source, &moved, "", MS_BIND, "")?;
                // A bind ignores the flags given with it, so a remount sets
                // them.
                mount_with("", &moved, "", MS_REMOUNT | MS_BIND | mount.flags, "")?;
            } else {
                mount_with(
                    &target.to_string_lossy(),
                    &moved.to_string_lossy(),
                    "",
                    MS_MOVE,
                    "",
                )?;
            }
        }
        // This program keeps the first root's disk in use, so a pivot would
        // free nothing. The stack is moved over that root instead.
        env::set_current_dir(STACK)?;
        mount_with(".", "/", "", MS_MOVE, "")?;
        unix_fs::chroot(".")?;
        env::set_current_dir("/")
    }

    fn set_up_link(&mut self) -> io::Result<()> {
        let ipv4 = datagram_socket(AF_INET)?;
        // The loopback, which a program in the guest can listen on, and the
        // host can relay a connection to, as `agent::relay` says.
        bring_up(&ipv4, LOOPBACK)?;
        if !Path::new("/sys/class/net").join(net::INTERFACE).exists() {
            return Ok(());
        }
        // The guest is alone on its link, so no address can be taken, and
        // IPv6 needn't wait to find out.
        let dad = format!("/proc/sys/net/ipv6/conf/{}/accept_dad", net::INTERFACE);
        fs::write(dad, "0")?;
        bring_up(&ipv4, net::INTERFACE)?;

        let mut request = interface_request(net::INTERFACE);
        request.data[..16].copy_from_slice(&ipv4_address(net::IPV4));
        ioctl_on(&ipv4, SIOCSIFADDR, &mut request)?;
        request.data[..16].copy_from_slice(&ipv4_address(net::ipv4_netmask()));
        ioctl_on(&ipv4, SIOCSIFNETMASK, &mut request)?;
        let device = CString::new(net::INTERFACE).map_err(io::Error::other)?;
        let mut route = RouteEntry {
            pad1: 0,
            destination: ipv4_address(Ipv4Addr::UNSPECIFIED),
            gateway: ipv4_address(net::IPV4_GATEWAY),
            mask: ipv4_address(Ipv4Addr::UNSPECIFIED),
            flags: RTF_UP | RTF_GATEWAY,
            pad2: 0,
            pad3: 0,
            pad4: ptr::null_mut(),
            metric: 0,
            device: device.as_ptr(),
            mtu: 0,
            window: 0,
            irtt: 0,
        };
        ioctl_on(&ipv4, SIOCADDRT, &mut route)?;

        let ipv6 = datagram_socket(AF_INET6)?;
        let mut request = interface_request(net::INTERFACE);
        ioctl_on(&ipv6, SIOCGIFINDEX, &mut request)?;
        let index = c_int::from_ne_bytes(request.data[..4].try_into().unwrap_or_default());
        let mut address = Ipv6Request {
            address: net::IPV6.octets(),
            prefix: u32::from(net::IPV6_PREFIX),
            index,
        };
        ioctl_on(&ipv6, SIOCSIFADDR, &mut address)?;
        let mut route = Ipv6Route {
            destination: Ipv6Addr::UNSPECIFIED.octets(),
            source: Ipv6Addr::UNSPECIFIED.octets(),
            gateway: net::IPV6_GATEWAY.octets(),
            kind: 0,
            destination_len: 0,
            source_len: 0,
            metric: 0,
            info: 0,
            flags: u32::from(RTF_UP | RTF_GATEWAY),
            index,
        };
        ioctl_on(&ipv6, SIOCADDRT, &mut route)?;
        wait_for_ipv6()?;

        // A layer's file may be a link to a resolver the guest doesn't run.
        let _ = fs::remove_file(RESOLVER);
        fs::create_dir_all("/etc")?;
        fs::write(RESOLVER, net::resolv_conf())
    }

    fn reap(&mut self) -> io::Result<Option<i32>> {
        // SAFETY: a null status pointer asks the kernel not to write one.
        match unsafe { waitpid(-1, ptr::null_mut(), WNOHANG) } {
            0 => Ok(None),
            -1 => {
                let error = io::Error::last_os_error();
                if error.raw_os_error() == Some(ECHILD) {
                    Ok(None)
                } else {
                    Err(error)
                }
            }
            pid => Ok(Some(pid)),
        }
    }

    fn power_off(&mut self) -> io::Result<()> {
        // SAFETY: neither call takes a pointer.
        unsafe {
            sync();
            reboot(RB_AUTOBOOT);
        }
        Err(io::Error::last_os_error())
    }
}

/// The children [`spawn`] started that haven't ended, each with where its
/// status goes, and whether a thread is reaping.
struct Children {
    waiting: BTreeMap<u32, SyncSender<io::Result<ExitStatus>>>,
    reaping: bool,
}

static CHILDREN: Mutex<Children> = Mutex::new(Children {
    waiting: BTreeMap::new(),
    reaping: false,
});

fn children() -> MutexGuard<'static, Children> {
    CHILDREN.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Starts `command`, and returns it with where its status arrives.
///
/// While a child started here runs, one thread reaps every child of the
/// process, and hands each of these its own status. Any other child it
/// reaps is an orphan, which is how orphans go while a program runs.
pub fn spawn(command: &mut Command) -> io::Result<(Child, Receiver<io::Result<ExitStatus>>)> {
    // Held from before the fork until the child is listed, so the reaper
    // can't take the child's status before it knows where to send it.
    let mut children = children();
    let child = command.spawn()?;
    let (sender, status) = sync_channel(1);
    children.waiting.insert(child.id(), sender);
    if !children.reaping {
        children.reaping = true;
        thread::spawn(reap);
    }
    Ok((child, status))
}

/// Reaps children until none that [`spawn`] started is left. If the process
/// has no child left at all, each that is still listed gets the error.
fn reap() {
    loop {
        let mut status: c_int = 0;
        // SAFETY: `waitpid` writes one `int` through this pointer, which is
        // valid for the whole call.
        let reaped = unsafe { waitpid(-1, &mut status, 0) };
        let error = (reaped == -1).then(io::Error::last_os_error);
        let mut children = children();
        match error {
            None => {
                if let Some(sender) = children.waiting.remove(&(reaped as u32)) {
                    let _ = sender.send(Ok(ExitStatus::from_raw(status)));
                }
            }
            Some(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Some(error) => {
                let code = error.raw_os_error().unwrap_or(ECHILD);
                for (_, sender) in mem::take(&mut children.waiting) {
                    let _ = sender.send(Err(io::Error::from_raw_os_error(code)));
                }
            }
        }
        if children.waiting.is_empty() {
            children.reaping = false;
            return;
        }
    }
}

/// Waits until `pipe` can be read without blocking, which includes having
/// closed, or until `ended` can, which tells of the program's end. Returns
/// whether `ended` can.
pub fn program_has_ended(pipe: BorrowedFd, ended: BorrowedFd) -> io::Result<bool> {
    readable([pipe, ended]).map(|[_, ended]| ended)
}

/// Waits until one of `fds` can be read without blocking, which includes
/// having closed, or, for a listening socket, having a connection to
/// accept. Returns which of them can.
pub fn readable<const N: usize>(fds: [BorrowedFd; N]) -> io::Result<[bool; N]> {
    let mut fds = fds.map(waiting_on);
    poll_retrying(&mut fds, FOREVER)?;
    Ok(fds.map(|fd| fd.revents != 0))
}

/// Makes `fd` the descriptor `target` too, which a program this process
/// execs inherits. It makes only calls that are safe between a fork and an
/// exec, so a `pre_exec` hook can make it.
pub fn inherit_as(fd: BorrowedFd, target: RawFd) -> io::Result<()> {
    if fd.as_raw_fd() == target {
        // `dup2` onto itself would leave the descriptor closed on exec.
        // SAFETY: `fcntl` with `F_SETFD` takes no pointer.
        return checked(unsafe { fcntl(target, F_SETFD, 0) }).map(drop);
    }
    // SAFETY: `dup2` takes no pointer.
    checked(unsafe { dup2(fd.as_raw_fd(), target) }).map(drop)
}

/// Whether `fd` can be read without blocking, which includes having closed,
/// within `milliseconds`.
pub fn readable_within(fd: BorrowedFd, milliseconds: c_int) -> io::Result<bool> {
    poll_retrying(&mut [waiting_on(fd)], milliseconds)
}

/// Whether the other end of `socket` has closed it, or has ended what it
/// sends. What it sent before that, and is still unread, doesn't hide it.
pub fn hung_up(socket: BorrowedFd) -> io::Result<bool> {
    poll_retrying(&mut [hang_up_of(socket)], 0)
}

/// Waits until `fd` can be read without blocking, which includes having
/// closed, or `socket` has [`hung_up`].
pub fn wait_readable_or_hung_up(fd: BorrowedFd, socket: BorrowedFd) -> io::Result<()> {
    poll_retrying(&mut [waiting_on(fd), hang_up_of(socket)], FOREVER).map(drop)
}

/// Waits until `fd` has room for a write or has closed, or `socket` has
/// [`hung_up`]. Returns whether `fd` has room and is open, because Linux
/// takes some of what is written to a terminal that a program has closed. A
/// write of more than the room blocks all the same, unless [`never_block`]
/// is set.
pub fn has_room_unless_hung_up(fd: BorrowedFd, socket: BorrowedFd) -> io::Result<bool> {
    let room = PollFd {
        events: POLLOUT,
        ..waiting_on(fd)
    };
    let mut fds = [room, hang_up_of(socket)];
    poll_retrying(&mut fds, FOREVER)?;
    Ok(fds[0].revents == POLLOUT)
}

/// Makes a read or a write that would block on `fd`, or on a duplicate of
/// it, fail with [`io::ErrorKind::WouldBlock`]. A write that has some room
/// writes that much.
pub fn never_block(fd: BorrowedFd) -> io::Result<()> {
    let on: c_int = 1;
    // SAFETY: `FIONBIO` reads one `int` through this pointer, which is valid
    // for the whole call.
    checked(unsafe { ioctl(fd.as_raw_fd(), FIONBIO, &on as *const c_int) }).map(drop)
}

/// A watch on what programs in the guest do to the files of some directories.
/// The kernel tells of nothing that another machine does there.
pub struct Watch(File);

/// What a [`Watch`] tells of in a directory: what is made or moved there, what
/// is moved away, what is written to, or what a program closes that it opened
/// only to read, which this one does too.
pub const MADE: u32 = IN_CREATE | IN_MOVED_TO;
pub const MOVED_AWAY: u32 = IN_MOVED_FROM;
pub const WRITTEN: u32 = IN_MODIFY;
pub const READ: u32 = IN_CLOSE_NOWRITE;
/// What a [`Watch`] says besides of a directory.
pub const DIRECTORY: u32 = IN_ISDIR;
/// What is written to or moved there, but the watch on the directory ends once
/// it told of one change.
pub const WRITTEN_ONCE: u32 = WRITTEN | IN_MOVED_TO | IN_ONESHOT;

/// What a [`Watch`] saw since it was last read.
pub struct Changes {
    /// The names of what changed, each with the number of its directory, and
    /// everything that happened to it, such as [`MADE`].
    pub names: BTreeMap<(i32, OsString), u32>,
    /// Whether the kernel had more to tell than it keeps.
    pub lost: bool,
}

impl Watch {
    /// A watch on no directory yet.
    pub fn new() -> io::Result<Watch> {
        // SAFETY: this call takes no pointers.
        let fd = unsafe { syscall(INOTIFY_INIT1, O_CLOEXEC | O_NONBLOCK) };
        let fd = checked(fd as c_int)?;
        // SAFETY: the call returned a new descriptor that nothing else owns.
        Ok(Watch(unsafe { File::from_raw_fd(fd) }))
    }

    /// Watches `directory` too, for `events`, which is [`WRITTEN_ONCE`], or
    /// any of [`MADE`], [`MOVED_AWAY`], [`WRITTEN`], and [`READ`]. Returns the
    /// number that its changes have, which is the one it had if it is watched
    /// already.
    pub fn add(&self, directory: &Path, events: u32) -> io::Result<i32> {
        let directory = CString::new(directory.as_os_str().as_bytes()).map_err(io::Error::other)?;
        let (fd, events) = (self.0.as_raw_fd(), events | IN_ONLYDIR);
        // SAFETY: the path is a `CString` that outlives the call.
        let added = unsafe { syscall(INOTIFY_ADD_WATCH, fd, directory.as_ptr(), events) };
        checked(added as c_int)
    }

    /// What the watch has seen, without waiting for more.
    pub fn changes(&mut self) -> io::Result<Changes> {
        let mut changes = Changes {
            names: BTreeMap::new(),
            lost: false,
        };
        let mut events = vec![0; bytes_waiting(self.0.as_fd())?];
        if events.is_empty() {
            return Ok(changes);
        }
        let count = self.0.read(&mut events)?;
        let mut rest = &events[..count];
        // Each is a `struct inotify_event`: the watch, the mask, a cookie,
        // and the length of the name, each 4 bytes, then the name, which NULs
        // fill up.
        while let Some((header, after)) = rest.split_first_chunk::<16>() {
            let word = |at: usize| {
                u32::from_ne_bytes([header[at], header[at + 1], header[at + 2], header[at + 3]])
            };
            let (name, after) = after.split_at((word(12) as usize).min(after.len()));
            let name = name.split(|byte| *byte == 0).next().unwrap_or_default();
            changes.lost |= word(4) & IN_Q_OVERFLOW != 0;
            if !name.is_empty() {
                let name = OsStr::from_bytes(name).to_owned();
                *changes.names.entry((word(0) as i32, name)).or_default() |= word(4);
            }
            rest = after;
        }
        Ok(changes)
    }
}

impl AsFd for Watch {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}

/// How many bytes `pipe` holds, which can be more than its nominal size.
pub fn bytes_waiting(pipe: BorrowedFd) -> io::Result<usize> {
    let mut count: c_int = 0;
    // SAFETY: `FIONREAD` writes one `int` through this pointer, which is valid
    // for the whole call.
    checked(unsafe { ioctl(pipe.as_raw_fd(), FIONREAD, &mut count as *mut c_int) })?;
    Ok(count as usize)
}

fn waiting_on(fd: BorrowedFd) -> PollFd {
    PollFd {
        fd: fd.as_raw_fd(),
        events: POLLIN,
        revents: 0,
    }
}

/// A hang-up of the other end. The kernel tells of one, and of an error,
/// whether or not it is asked to, but of an end that only stops sending just
/// when it is.
fn hang_up_of(socket: BorrowedFd) -> PollFd {
    PollFd {
        events: POLLRDHUP,
        ..waiting_on(socket)
    }
}

/// Whether any of `fds` is ready within `milliseconds`.
fn poll_retrying(fds: &mut [PollFd], milliseconds: c_int) -> io::Result<bool> {
    loop {
        // SAFETY: the pointer and count describe `fds`, which outlives the call.
        let polled = unsafe { poll(fds.as_mut_ptr(), fds.len() as c_ulong, milliseconds) };
        match checked(polled) {
            Ok(ready) => return Ok(ready != 0),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}

/// Mounts the share whose device has `tag` on the directory `target`. Its
/// files keep their modes, but the guest makes no device of a device file,
/// and runs no program as its owner.
pub fn mount_share(tag: &str, target: &Path) -> io::Result<()> {
    mount_with(tag, &text(target)?, "virtiofs", MS_NOSUID | MS_NODEV, "")
}

/// Mounts the one file `name` of the share whose device has `tag` on the file
/// `target`, as [`mount_share`] mounts a directory. The share's root is
/// mounted only on the way, as [`staged`] says, so nothing in the guest can
/// reach it.
pub fn mount_file_share(tag: &str, name: &OsStr, target: &Path) -> io::Result<()> {
    let target = text(target)?;
    staged(tag, |stage| {
        let file = text(&stage.join(name))?;
        mount_with(&file, &target, "", MS_BIND, "")?;
        // A bind keeps none of the flags of the mount it comes from.
        let flags = MS_REMOUNT | MS_BIND | MS_NOSUID | MS_NODEV;
        mount_with("", &target, "", flags, "")
    })
}

/// Mounts an overlay on `target`, with what `target` holds below, and above
/// it the [`share::UPPER`] directory of the share whose device has `tag`,
/// which it makes with `target`'s mode if it is missing. Overlayfs works in
/// the share's [`share::WORK`] directory, which it makes too. The share's
/// root is mounted only on the way, as [`staged`] says, because the overlay
/// keeps a mount of its own. Returns the share's [`share::MADE`], which it
/// makes if it is missing, to read and to add to.
///
/// With `xino=on`, a directory that only the share has shows the inode number
/// the share gives it. Without it, overlayfs counts up a new one each time the
/// kernel's cache drops the directory. What is below gets the top bit set in
/// its number, so the root's own overlay, which every program is in, goes
/// without.
pub fn mount_overlay_share(tag: &str, target: &Path) -> io::Result<File> {
    let target = text(target)?;
    staged(tag, |stage| {
        let (upper, work) = (stage.join(share::UPPER), stage.join(share::WORK));
        let mode = fs::metadata(&target)?.permissions().mode() & 0o7777;
        match unix_fs::DirBuilderExt::mode(&mut fs::DirBuilder::new(), mode).create(&upper) {
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            made => made?,
        }
        fs::create_dir_all(&work)?;
        let lower = std::slice::from_ref(&target);
        let options = root::overlay_options(lower, &text(&upper)?, &text(&work)?);
        mount_with(
            "overlay",
            &target,
            "overlay",
            MS_NOSUID | MS_NODEV,
            &format!("{options},xino=on"),
        )?;
        (File::options().read(true).append(true).create(true)).open(stage.join(share::MADE))
    })
}

/// Mounts the share whose device has `tag` in a directory of its own in
/// `/run`, calls `mount` with that directory, then detaches the share there,
/// and removes the directory. Returns what `mount` did. SPEC.md reserves
/// `/run`, so no share is mounted there.
fn staged<T>(tag: &str, mount: impl FnOnce(&Path) -> io::Result<T>) -> io::Result<T> {
    let stage = format!("/run/{tag}");
    fs::create_dir_all(&stage)?;
    mount_with(tag, &stage, "virtiofs", MS_NOSUID | MS_NODEV, "")?;
    let mounted = mount(Path::new(&stage));
    let staged = CString::new(stage.as_str()).map_err(io::Error::other)?;
    // SAFETY: the path is a `CString` that outlives the call.
    let detached = checked(unsafe { umount2(staged.as_ptr(), MNT_DETACH) });
    // The mount's own error says more than what fails after it.
    let mounted = mounted?;
    detached.and_then(|_| fs::remove_dir(&stage))?;
    Ok(mounted)
}

/// `path` as text, which `mount` takes.
fn text(path: &Path) -> io::Result<String> {
    (path.to_str().map(str::to_owned))
        .ok_or_else(|| io::Error::other("a share's guest path isn't text"))
}

/// Binds what `source` is over what `target` is, where it then shows as
/// well. Either may be a handle opened with `O_PATH`, and the source can be
/// hidden by a mount since it was opened.
pub fn bind(source: &File, target: &File) -> io::Result<()> {
    let handle = |file: &File| format!("/proc/self/fd/{}", file.as_raw_fd());
    mount_with(&handle(source), &handle(target), "", MS_BIND, "")
}

/// Opens what is at `path` with `O_PATH`, which only names it, following a
/// final symlink if `follow`. std can't, because on musl it masks `O_PATH`
/// out of the flags it is given.
pub fn open_path(path: &Path, follow: bool) -> io::Result<File> {
    let path = CString::new(path.as_os_str().as_bytes()).map_err(io::Error::other)?;
    let flags = O_PATH | O_CLOEXEC | if follow { 0 } else { O_NOFOLLOW };
    // SAFETY: the path is a `CString` that outlives the call.
    let fd = checked(unsafe { open(path.as_ptr(), flags) })?;
    // SAFETY: `open` returned a new descriptor that nothing else owns.
    Ok(unsafe { File::from_raw_fd(fd) })
}

/// Renames `from` to `to`, unless something is at `to`, which fails as
/// `AlreadyExists`.
pub fn rename_unless_there(from: &Path, to: &Path) -> io::Result<()> {
    let text = |path: &Path| CString::new(path.as_os_str().as_bytes()).map_err(io::Error::other);
    let (from, to) = (text(from)?, text(to)?);
    // SAFETY: both paths are `CString`s that outlive the call.
    let renamed = unsafe {
        syscall(
            RENAMEAT2,
            AT_FDCWD,
            from.as_ptr(),
            AT_FDCWD,
            to.as_ptr(),
            RENAME_NOREPLACE,
        )
    };
    match renamed {
        -1 => Err(io::Error::last_os_error()),
        _ => Ok(()),
    }
}

/// Connects to `port` on the host over vsock. The connection is
/// close-on-exec, so no program that this process starts holds it.
pub fn connect_to_host(port: u32) -> io::Result<File> {
    connect_from(vsock()?, port)
}

/// Connects the vsock socket `stream` to `port` on the host.
fn connect_from(stream: File, port: u32) -> io::Result<File> {
    let (address, length) = vsock_address(HOST_CID, port);
    // SAFETY: `address` outlives the call, and `length` is its size.
    checked(unsafe { connect(stream.as_raw_fd(), &address, length) })?;
    Ok(stream)
}

/// Connects to `port` on the host as [`connect_to_host`] does, but from a
/// port that [`is_reserved`], so that the host can tell this connection from
/// the agent's. It fails for a process that isn't root.
pub fn connect_reserved(port: u32) -> io::Result<File> {
    /// Each connection takes the port after the last one's, so that none
    /// takes a port whose last connection the host may still hold.
    static NEXT: AtomicU32 = AtomicU32::new(0);
    const ANY_CID: u32 = u32::MAX;
    const RESERVED: u32 = 1023;
    const { assert!(is_reserved(RESERVED) && !is_reserved(RESERVED + 1)) };
    let stream = vsock()?;
    let mut taken = Ok(());
    for _ in 0..RESERVED {
        let from = 1 + NEXT.fetch_add(1, Ordering::Relaxed) % RESERVED;
        let (address, length) = vsock_address(ANY_CID, from);
        // SAFETY: `address` outlives the call, and `length` is its size.
        taken = checked(unsafe {
            bind_socket(stream.as_raw_fd(), (&raw const address).cast(), length)
        })
        .map(drop);
        if !matches!(&taken, Err(error) if error.kind() == io::ErrorKind::AddrInUse) {
            break;
        }
    }
    taken?;
    connect_from(stream, port)
}

/// A new vsock socket, which is close-on-exec.
fn vsock() -> io::Result<File> {
    // SAFETY: this call takes no pointers.
    let fd = checked(unsafe { socket(AF_VSOCK, SOCK_STREAM | SOCK_CLOEXEC, 0) })?;
    // SAFETY: `socket` returned a new descriptor that nothing else owns.
    Ok(unsafe { File::from_raw_fd(fd) })
}

/// The vsock address of `port` of the machine `cid`, and its size.
fn vsock_address(cid: u32, port: u32) -> (VsockAddress, u32) {
    let address = VsockAddress {
        family: AF_VSOCK as u16,
        reserved: 0,
        port,
        cid,
        flags: 0,
        zero: [0; 3],
    };
    (address, size_of::<VsockAddress>() as u32)
}

/// Opens a new terminal of this size. Returns its controlling side, which
/// stands in for the screen and the keyboard, and the side a program runs
/// in.
pub fn open_terminal(size: Size) -> io::Result<(File, File)> {
    let controller = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(O_NOCTTY)
        .open("/dev/ptmx")?;
    let unlocked: c_int = 0;
    // SAFETY: `TIOCSPTLCK` reads one `int` through this pointer, which is
    // valid for the whole call.
    checked(unsafe {
        ioctl(
            controller.as_raw_fd(),
            TIOCSPTLCK,
            &unlocked as *const c_int,
        )
    })?;
    resize(controller.as_fd(), size)?;
    // SAFETY: `TIOCGPTPEER` takes open flags, not a pointer.
    let fd = checked(unsafe {
        ioctl(
            controller.as_raw_fd(),
            TIOCGPTPEER,
            (O_RDWR | O_NOCTTY | O_CLOEXEC) as c_ulong,
        )
    })?;
    // SAFETY: the call returned a new descriptor that nothing else owns.
    let terminal = unsafe { File::from_raw_fd(fd) };
    Ok((controller, terminal))
}

/// Sets the size of the terminal that `terminal` is either side of. The
/// program in it gets `SIGWINCH`.
pub fn resize(terminal: BorrowedFd, size: Size) -> io::Result<()> {
    let window = WindowSize {
        rows: size.rows,
        columns: size.columns,
        x_pixels: 0,
        y_pixels: 0,
    };
    // SAFETY: `TIOCSWINSZ` reads one `struct winsize` through this pointer,
    // which is valid for the whole call.
    checked(unsafe {
        ioctl(
            terminal.as_raw_fd(),
            TIOCSWINSZ,
            &window as *const WindowSize,
        )
    })?;
    Ok(())
}

const SIGKILL: c_int = 9;
const SIGTERM: c_int = 15;
const SIGSTOP: c_int = 19;

fn send_signal(target: c_int, signal: c_int) -> io::Result<()> {
    // SAFETY: `kill` takes no pointer.
    checked(unsafe { kill(target, signal) })?;
    Ok(())
}

/// Sends the process `pid` `SIGTERM`.
pub fn terminate(pid: u32) -> io::Result<()> {
    signal_process(pid, SIGTERM)
}

fn signal_process(pid: u32, signal: c_int) -> io::Result<()> {
    let pid = c_int::try_from(pid).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    send_signal(pid, signal)
}

/// Sends every process in process group `group` `SIGTERM` (or `SIGKILL` when
/// `force` is true).
pub fn kill_group(group: u32, force: bool) -> io::Result<()> {
    let group = c_int::try_from(group).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    send_signal(-group, if force { SIGKILL } else { SIGTERM })
}

/// Whether the process group `group` holds a process, which includes one
/// that has ended and isn't reaped yet.
pub fn group_runs(group: u32) -> bool {
    let Ok(group) = c_int::try_from(group) else {
        return false;
    };
    // SAFETY: `kill` takes no pointer, and signal 0 only checks that a
    // process is there.
    match checked(unsafe { kill(-group, 0) }) {
        Ok(_) => true,
        Err(error) => error.raw_os_error() != Some(ESRCH),
    }
}

/// The process groups of the process `pid`, and of each process beneath it. A
/// process whose parent has ended is beneath it no longer, so this has to come
/// before `pid` ends.
pub fn groups_beneath(pid: u32) -> BTreeSet<u32> {
    let mut groups = BTreeSet::from([pid]);
    // To signal group 1 is to signal every process.
    let beneath = beneath(&[pid], &processes()).into_iter();
    let beneath = beneath.map(|[_, _, group]| group);
    groups.extend(beneath.filter(|group| *group > 1));
    groups
}

/// The process ids of the children of the process `pid`.
pub fn children_of(pid: u32) -> Vec<u32> {
    (processes().into_iter())
        .filter(|[_, parent, _]| *parent == pid)
        .map(|[own, _, _]| own)
        .collect()
}

/// How long [`kill_tree`] looks for processes, and waits for each to stop. One
/// stops at once, unless the kernel holds it, such as for a file system that
/// never answers.
const STOP_WITHIN: Duration = Duration::from_secs(5);

/// Kills the process `pid`, and each process beneath it, also one that is
/// started meanwhile. One that has ended meanwhile needs nothing.
pub fn kill_tree(pid: u32) {
    kill_tree_among(pid, Instant::now() + STOP_WITHIN, processes);
}

/// [`kill_tree`], which kills what it has found at `until`, and where `look`
/// lists each process, as [`processes`] does.
fn kill_tree_among(pid: u32, until: Instant, mut look: impl FnMut() -> Vec<[u32; 3]>) {
    // All are found before one is killed, because a process whose parent has
    // ended is no longer beneath it. Each is stopped once it is found, so the
    // tree is whole when a look finds no other.
    let mut tree = vec![pid];
    let mut stopped = 0;
    loop {
        for &pid in &tree[stopped..] {
            stop(pid, until);
        }
        stopped = tree.len();
        let started = beneath(&tree, &look());
        tree.extend(started.into_iter().map(|[own, _, _]| own));
        if stopped == tree.len() || Instant::now() >= until {
            break;
        }
    }
    // Children go first, because Linux lets a stopped group go on when the end
    // of a parent orphans it.
    for pid in tree.into_iter().rev() {
        let _ = signal_process(pid, SIGKILL);
    }
}

/// Stops the process `pid`, and waits for that until `until`, because a thread
/// that is starting a process finishes that first. With `vfork`, it finishes
/// once that process runs its program, so a parent has to stop before its
/// children.
fn stop(pid: u32, until: Instant) {
    if signal_process(pid, SIGSTOP).is_ok() {
        while !is_stopped(pid) && Instant::now() < until {
            #[expect(
                clippy::disallowed_methods,
                reason = "the kernel tells only a process's parent that it has stopped"
            )]
            thread::sleep(Duration::from_millis(1));
        }
    }
}

/// Whether each thread of the process `pid` is stopped, or has ended.
fn is_stopped(pid: u32) -> bool {
    let threads = fs::read_dir(format!("/proc/{pid}/task"));
    (threads.into_iter().flatten().flatten())
        .filter_map(|thread| stat(&thread.path()))
        // A tracer stops one as `t`.
        .all(|(state, _)| matches!(&*state, "T" | "t" | "Z" | "X"))
}

/// Each TCP connection of the process `pid` to one of the addresses in `to`,
/// also one that is still being made. The process has it too, so it finds one
/// that is shut down here closed.
pub fn connections_to(pid: u32, to: &[SocketAddr]) -> io::Result<Vec<TcpStream>> {
    // Each by its inode, which is 0 for one that no process has any longer.
    let mut sockets = BTreeSet::new();
    for file in ["tcp", "tcp6"] {
        // A kernel without IPv6 has no `tcp6`.
        let listed = fs::read_to_string(format!("/proc/{pid}/net/{file}")).unwrap_or_default();
        for line in listed.lines().skip(1) {
            let mut fields = line.split_ascii_whitespace();
            if let (Some(remote), Some(inode)) = (fields.nth(2), fields.nth(6))
                && remote_address(remote).is_some_and(|remote| to.contains(&remote))
                && let Ok(inode @ 1..) = inode.parse::<u64>()
            {
                sockets.insert(inode);
            }
        }
    }
    let mut connections = Vec::new();
    if sockets.is_empty() {
        return Ok(connections);
    }
    // SAFETY: the call takes no pointer, and returns a new descriptor.
    let process = unsafe { new_fd(syscall(PIDFD_OPEN, pid, 0)) }?;
    for entry in fs::read_dir(format!("/proc/{pid}/fd"))?.flatten() {
        let is_one = |found: io::Result<fs::Metadata>| {
            found.is_ok_and(|found| found.file_type().is_socket() && sockets.contains(&found.ino()))
        };
        let number = entry.file_name().to_str().and_then(|it| it.parse().ok());
        let (true, Some(number)) = (is_one(fs::metadata(entry.path())), number) else {
            continue;
        };
        let number: c_int = number;
        // SAFETY: as above.
        let copy = unsafe { new_fd(syscall(PIDFD_GETFD, process.as_raw_fd(), number, 0)) };
        // The process can close it at any time, and the number can then be
        // another socket's.
        if let Ok(copy) = copy.map(File::from)
            && is_one(copy.metadata())
        {
            connections.push(TcpStream::from(OwnedFd::from(copy)));
        }
    }
    Ok(connections)
}

/// The descriptor that a system call `returned`.
///
/// # Safety
///
/// A `returned` that isn't an error is an open descriptor that nothing else
/// owns.
unsafe fn new_fd(returned: c_long) -> io::Result<OwnedFd> {
    match RawFd::try_from(returned) {
        // SAFETY: the caller says that this is an open descriptor of its own.
        Ok(fd) if fd >= 0 => Ok(unsafe { OwnedFd::from_raw_fd(fd) }),
        _ => Err(io::Error::last_os_error()),
    }
}

/// The address in `text`, from a line of `/proc/net/tcp` or `/proc/net/tcp6`:
/// each 32 bits of it in hexadecimal, as this machine reads them, a `:`, and
/// the port. An IPv4 address in an IPv6 socket is that IPv4 address.
fn remote_address(text: &str) -> Option<SocketAddr> {
    let (address, port) = text.split_once(':')?;
    let words = (0..address.len()).step_by(8).map(|at| {
        let word = address.get(at..at + 8)?;
        Some(u32::from_str_radix(word, 16).ok()?.to_ne_bytes())
    });
    let bytes = words.collect::<Option<Vec<[u8; 4]>>>()?.concat();
    let address = match <[u8; 4]>::try_from(&bytes[..]) {
        Ok(bytes) => IpAddr::from(bytes),
        Err(_) => IpAddr::from(<[u8; 16]>::try_from(&bytes[..]).ok()?),
    };
    let port = u16::from_str_radix(port, 16).ok()?;
    Some(SocketAddr::new(address.to_canonical(), port))
}

/// Each of `processes` that is beneath one of `above`, and isn't one of them.
/// Each comes after its parent.
fn beneath(above: &[u32], processes: &[[u32; 3]]) -> Vec<[u32; 3]> {
    let mut beneath = Vec::new();
    let mut parents = above.to_vec();
    while let Some(of) = parents.pop() {
        let of_it =
            (processes.iter()).filter(|[own, parent, _]| *parent == of && !above.contains(own));
        for process in of_it {
            parents.push(process[0]);
            beneath.push(*process);
        }
    }
    beneath
}

/// Each process, with its parent and its group.
fn processes() -> Vec<[u32; 3]> {
    (fs::read_dir("/proc").into_iter().flatten().flatten())
        .filter_map(|entry| Some(stat(&entry.path())?.1))
        .collect()
}

/// The state of the process or the thread whose directory in `/proc` is
/// `directory`, and its id, its parent, and its group.
fn stat(directory: &Path) -> Option<(String, [u32; 3])> {
    let stat = fs::read(directory.join("stat")).ok()?;
    let stat = String::from_utf8_lossy(&stat);
    // The name can hold anything, a `)` too. The rest comes after it.
    let (own, rest) = (stat.split_once(' ')?.0, stat.rsplit_once(") ")?.1);
    let mut rest = rest.split(' ');
    let state = rest.next()?.to_owned();
    let numbers = [own, rest.next()?, rest.next()?].map(|number| number.parse().ok());
    let [Some(own), Some(parent), Some(group)] = numbers else {
        return None;
    };
    Some((state, [own, parent, group]))
}

/// Starts a session whose controlling terminal is standard input, as a
/// login does. It only makes system calls, so it can run between fork and
/// exec too.
pub fn take_terminal() -> io::Result<()> {
    // SAFETY: neither call takes a pointer.
    unsafe {
        checked(setsid())?;
        checked(ioctl(0, TIOCSCTTY, 0 as c_ulong))?;
    }
    Ok(())
}

/// Moves this process to a network of its own, which has a loopback and
/// nothing else, so no IP connection of its own, or of what it starts, leaves
/// the guest.
pub fn leave_network() -> io::Result<()> {
    // macOS has no `unshare` to link, and `ap` there links this function too.
    // SAFETY: this call takes no pointers.
    let left = unsafe { syscall(UNSHARE, CLONE_NEWNET) };
    checked(left as c_int)?;
    bring_up(&datagram_socket(AF_INET)?, LOOPBACK)
}

/// Makes this thread, and no other, open files as the user and the group
/// `id`, without root's power to open any file. It keeps its other groups,
/// of which the init has none, and its user, so no process of `id`'s can
/// signal it. A thread that isn't root stays as it is.
pub fn open_files_as(id: u32) -> io::Result<()> {
    // macOS has neither call to link, as `unshare` above.
    //
    // Each returns the ID from before, and never an error, so a second call,
    // with an ID that no user has, tells whether the first one worked.
    let set = |call: c_long, id: u32| {
        // SAFETY: neither call takes a pointer.
        unsafe { syscall(call, id) }
    };
    match set(SETFSUID, u32::MAX) {
        0 => {}
        // The kernel refused the call, so this thread may still be root.
        ..0 => return Err(io::Error::last_os_error()),
        _ => return Ok(()),
    }
    for call in [SETFSGID, SETFSUID] {
        set(call, id);
        if set(call, u32::MAX) != c_long::from(id) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
    }
    Ok(())
}

/// Waits until the link's IPv6 address can be used. The kernel finishes
/// bringing the link up on a worker of its own, and until then the address
/// is tentative, and nothing can send from it.
fn wait_for_ipv6() -> io::Result<()> {
    let started = Instant::now();
    while net::tentative(&fs::read_to_string("/proc/net/if_inet6")?) != Some(false) {
        if started.elapsed() > LINK_WAIT {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "the link's IPv6 address never became usable",
            ));
        }
        #[expect(
            clippy::disallowed_methods,
            reason = "the kernel tells nothing when the address stops being tentative, so the init looks again"
        )]
        thread::sleep(LINK_POLL);
    }
    Ok(())
}

/// A socket of `family` to configure the link through.
fn datagram_socket(family: c_int) -> io::Result<File> {
    // SAFETY: socket takes no pointers.
    let fd = checked(unsafe { socket(family, SOCK_DGRAM | SOCK_CLOEXEC, 0) })?;
    // SAFETY: the kernel just returned this descriptor, and nothing else owns
    // it.
    Ok(unsafe { File::from_raw_fd(fd) })
}

/// A `struct ifreq` that names the interface `name`, which is shorter than
/// 16 bytes.
fn interface_request(name: &str) -> InterfaceRequest {
    let mut request = InterfaceRequest {
        name: [0; 16],
        data: [0; 24],
    };
    request.name[..name.len()].copy_from_slice(name.as_bytes());
    request
}

/// Brings the interface `name` up, through `socket`.
fn bring_up(socket: &File, name: &str) -> io::Result<()> {
    let mut request = interface_request(name);
    ioctl_on(socket, SIOCGIFFLAGS, &mut request)?;
    let mut flags = [request.data[0], request.data[1]];
    flags = (c_short::from_ne_bytes(flags) | IFF_UP).to_ne_bytes();
    request.data[..2].copy_from_slice(&flags);
    ioctl_on(socket, SIOCSIFFLAGS, &mut request)
}

/// A `struct sockaddr_in` for `address`, with no port.
fn ipv4_address(address: Ipv4Addr) -> [u8; 16] {
    let mut bytes = [0; 16];
    bytes[..2].copy_from_slice(&(AF_INET as u16).to_ne_bytes());
    bytes[4..8].copy_from_slice(&address.octets());
    bytes
}

/// An `ioctl` on `socket` whose argument is a `T` that it may read and
/// write.
fn ioctl_on<T>(socket: &File, request: c_ulong, argument: &mut T) -> io::Result<()> {
    // SAFETY: each request this is given takes a pointer to the structure
    // that `T` declares, which lives across the call. Any pointer inside it
    // is null or points to memory the caller keeps alive.
    checked(unsafe { ioctl(socket.as_raw_fd(), request, ptr::from_mut(argument)) })?;
    Ok(())
}

/// Every virtio-blk disk, with its serial.
fn disks() -> io::Result<Vec<(String, String)>> {
    let mut disks = Vec::new();
    for entry in fs::read_dir("/sys/block")? {
        let name = entry?.file_name().to_string_lossy().into_owned();
        if !name.starts_with("vd") {
            continue;
        }
        let serial = fs::read_to_string(format!("/sys/block/{name}/serial"))?;
        disks.push((name, serial.trim().to_owned()));
    }
    Ok(disks)
}

/// `mount(2)` with arguments made at run time. An empty type or data passes
/// none.
fn mount_with(
    source: &str,
    target: &str,
    fstype: &str,
    flags: c_ulong,
    data: &str,
) -> io::Result<()> {
    let text = |value: &str| CString::new(value).map_err(io::Error::other);
    let (source, target) = (text(source)?, text(target)?);
    let (fstype, data) = (text(fstype)?, text(data)?);
    let or_null = |value: &CString| match value.is_empty() {
        true => ptr::null(),
        false => value.as_ptr(),
    };
    // SAFETY: every pointer is null or comes from a `CString` that outlives
    // the call.
    checked(unsafe {
        mount(
            source.as_ptr(),
            target.as_ptr(),
            or_null(&fstype),
            flags,
            or_null(&data).cast(),
        )
    })?;
    Ok(())
}

/// The size of a block of the guest's memory: what the kernel adds or takes
/// at a time.
pub fn memory_block_size() -> io::Result<u64> {
    let size = fs::read_to_string(Path::new(MEMORY_BLOCKS).join("block_size_bytes"))?;
    let bytes = u64::from_str_radix(size.trim(), 16).map_err(io::Error::other)?;
    if bytes == 0 {
        return Err(io::Error::other("memory block size is zero"));
    }
    Ok(bytes)
}

/// The program of the desktop's compositor, as the kernel command line
/// names it, or `None` in a boot with no desktop.
pub fn compositor() -> io::Result<Option<PathBuf>> {
    let line = fs::read_to_string(COMMAND_LINE)?;
    Ok(root::compositor(&line).map(PathBuf::from))
}

/// Whether the agent may call an agent, as the kernel command line says.
pub fn calls() -> io::Result<bool> {
    Ok(root::calls(&fs::read_to_string(COMMAND_LINE)?))
}

/// Adds the memory that the host mapped past what the guest booted with, as
/// the kernel command line says, and brings it online. The kernel takes
/// memory a block at a time, so a part of a block at the end is left out. A
/// block that is online already is left as it is, so a second call adds
/// nothing, and a guest whose command line names no more memory has none to
/// add.
///
/// On x86_64 the kernel exposes `probe` in sysfs, so each missing block is
/// probed and onlined directly. On arm64 there is no `probe` file; instead
/// the host attaches a virtio-mem device and this enables auto-onlining,
/// asks the host over [`MEMORY_PORT`] to grow it, and waits until the online
/// blocks reach the mapped size.
pub fn grow_memory() -> io::Result<()> {
    let Some(mapped) = root::mapped_memory(&fs::read_to_string(COMMAND_LINE)?) else {
        return Ok(());
    };
    let size = memory_block_size()?;
    let blocks = Path::new(MEMORY_BLOCKS);
    if blocks.join("probe").exists() {
        grow_memory_by_probe(blocks, mapped, size)
    } else {
        grow_memory_by_virtio(blocks, mapped, size)
    }
}

fn grow_memory_by_probe(blocks: &Path, mapped: u64, size: u64) -> io::Result<()> {
    for index in 0..mapped / size {
        let block = blocks.join(format!("memory{index}"));
        match fs::read_to_string(block.join("online")) {
            Ok(online) if online.trim() == "1" => continue,
            // Added by an earlier call that couldn't bring it online.
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                fs::write(blocks.join("probe"), format!("{:#x}", index * size))?;
            }
            Err(error) => return Err(error),
        }
        fs::write(block.join("state"), "online")?;
    }
    Ok(())
}

fn grow_memory_by_virtio(blocks: &Path, mapped: u64, size: u64) -> io::Result<()> {
    let target = (mapped / size) * size;
    if online_blocks(blocks, size)? >= target {
        return Ok(());
    }
    fs::write(blocks.join("auto_online_blocks"), "online")?;
    // Listen for kernel uevents before asking the host, so no block can come
    // online before we start waiting.
    let mut uevents = open_uevents()?;
    let mut host = connect_to_host(MEMORY_PORT)?;
    // Wait for the host to accept and close, confirming the request arrived.
    let _ = host.read(&mut [0]);
    drop(host);
    let deadline = Instant::now() + MEMORY_WAIT;
    let mut scratch = [0; 4096];
    loop {
        if online_blocks(blocks, size)? >= target {
            return Ok(());
        }
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "timed out waiting for virtio-mem to bring memory online",
            ));
        };
        let wait = remaining.as_millis().min(MEMORY_POLL as u128) as c_int;
        if poll_retrying(&mut [waiting_on(uevents.as_fd())], wait)? {
            while matches!(uevents.read(&mut scratch), Ok(n) if n > 0) {}
        }
    }
}

/// Opens a non-blocking netlink socket subscribed to kernel uevents.
fn open_uevents() -> io::Result<File> {
    // SAFETY: this call takes no pointers.
    let fd = checked(unsafe {
        socket(
            AF_NETLINK,
            SOCK_DGRAM | SOCK_CLOEXEC | SOCK_NONBLOCK,
            NETLINK_KOBJECT_UEVENT,
        )
    })?;
    // SAFETY: `socket` returned a new descriptor that nothing else owns.
    let file = unsafe { File::from_raw_fd(fd) };
    let address = NetlinkAddress {
        family: AF_NETLINK as u16,
        pad: 0,
        pid: 0,
        groups: 1,
    };
    // SAFETY: `address` outlives the call, and `size_of` gives its size.
    checked(unsafe {
        bind_socket(
            fd,
            (&raw const address).cast(),
            size_of::<NetlinkAddress>() as u32,
        )
    })?;
    Ok(file)
}

/// Brings any offline memory block online, and returns the total bytes of
/// online memory blocks. Counts blocks by directory entry rather than
/// assuming contiguous indices from 0.
fn online_blocks(blocks: &Path, size: u64) -> io::Result<u64> {
    let mut online = 0;
    for entry in fs::read_dir(blocks)? {
        let path = entry?.path();
        let is_block = path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_prefix("memory"))
            .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()));
        if !is_block {
            continue;
        }
        let state = match fs::read_to_string(path.join("online")) {
            Ok(state) => state,
            // A block mid-hotplug may not have exposed its files yet.
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if state.trim() != "1" {
            let _ = fs::write(path.join("state"), "online");
            match fs::read_to_string(path.join("online")) {
                Ok(state) if state.trim() == "1" => {}
                _ => continue,
            }
        }
        online += size;
    }
    Ok(online)
}

/// Moves the clock on by `microseconds`, or back if they are negative. The
/// kernel adds them to its clock at that moment, so a guest that doesn't run
/// for a while before the call still ends up right.
pub fn step_clock(microseconds: i64) -> io::Result<()> {
    let mut change = Timex::adding(microseconds);
    // SAFETY: `change` is as large as the struct that the call reads and
    // writes.
    checked(unsafe { adjtimex(&raw mut change) }).map(drop)
}

/// A call's result, or its error when it returns -1, as these calls do.
fn checked(result: c_int) -> io::Result<c_int> {
    if result == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(result)
    }
}

fn path(target: &CStr) -> &Path {
    Path::new(OsStr::from_bytes(target.to_bytes()))
}

/// The subdirectory under [`UPPER`] that backs a mount sharing the writable
/// layer's tmpfs limit, if `target` is one.
fn shared_tmpfs_dir(target: &Path) -> Option<&'static str> {
    if target == Path::new("/tmp") {
        Some("tmp")
    } else if target == Path::new("/dev/shm") {
        Some("shm")
    } else {
        None
    }
}

/// How [`Linux::stack_layers`] carries a mount in [`MOUNTS`] into [`STACK`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StackMount {
    /// Move the mount into [`STACK`] with `MS_MOVE`.
    Move,
    /// Already carried into [`STACK`] when an earlier parent mount moved.
    MovedWithParent,
    /// Replaced with a bind mount from [`UPPER`] so it shares the writable
    /// tmpfs limit.
    SharedTmpfs(&'static str),
}

fn stack_mount(target: &Path) -> StackMount {
    if let Some(dir) = shared_tmpfs_dir(target) {
        return StackMount::SharedTmpfs(dir);
    }
    for earlier in &MOUNTS {
        let ancestor = path(earlier.target);
        if ancestor == target {
            break;
        }
        if shared_tmpfs_dir(ancestor).is_none() && target.starts_with(ancestor) {
            return StackMount::MovedWithParent;
        }
    }
    StackMount::Move
}

/// Holds what this file declares by hand to the `libc` crate, for each target
/// that the tests are built or linted for.
#[cfg(all(test, target_os = "linux"))]
mod oracle {
    use super::*;
    use std::mem::offset_of;

    #[test]
    #[cfg(target_endian = "little")]
    fn a_remote_address_is_read_as_the_kernel_writes_it() {
        for (text, address) in [
            ("0100007F:1F90", Some("127.0.0.1:8080")),
            ("00000000000000000000000001000000:0050", Some("[::1]:80")),
            (
                "0000000000000000FFFF00000100007F:01BB",
                Some("127.0.0.1:443"),
            ),
            ("0100007F", None),
            ("0100007:1F90", None),
            ("0100007F0100007F:1F90", None),
            ("0100007F:11F90", None),
        ] {
            let expected = address.map(|address| address.parse().unwrap());
            assert_eq!(remote_address(text), expected, "{text}");
        }
    }

    /// Each constant is the one that `libc` has by the same name.
    macro_rules! constants {
        ($($name:ident)*) => {
            const _: () = {
                $(assert!($name as i128 == libc::$name as i128, stringify!($name));)*
            };
        };
    }

    /// Each struct has the size of `libc`'s, and each of its fields is where
    /// the field it names there is.
    macro_rules! layouts {
        ($($ours:ident $theirs:ident { $($field:ident $named:ident)* })*) => {
            const _: () = {
                $(
                    assert!(size_of::<$ours>() == size_of::<libc::$theirs>());
                    $(assert!(offset_of!($ours, $field) == offset_of!(libc::$theirs, $named));)*
                )*
            };
        };
    }

    constants! {
        WNOHANG ADJ_SETOFFSET ECHILD ESRCH ELOOP RB_AUTOBOOT
        AF_VSOCK AF_INET AF_INET6 AF_NETLINK NETLINK_KOBJECT_UEVENT
        SOCK_STREAM SOCK_DGRAM SOCK_CLOEXEC SOCK_NONBLOCK
        POLLIN POLLOUT POLLRDHUP F_SETFD FIONREAD FIONBIO
        IN_MODIFY IN_CLOSE_NOWRITE IN_MOVED_FROM IN_MOVED_TO IN_CREATE
        IN_Q_OVERFLOW IN_ONLYDIR IN_ISDIR IN_ONESHOT
        MS_RDONLY MS_MOVE MS_NOSUID MS_NODEV MS_REMOUNT MS_BIND MNT_DETACH
        O_RDWR O_NOCTTY O_CLOEXEC O_NOFOLLOW O_NONBLOCK O_PATH
        TIOCSCTTY TIOCSWINSZ TIOCSPTLCK TIOCGPTPEER
        SIOCADDRT SIOCGIFFLAGS SIOCSIFFLAGS SIOCSIFADDR SIOCSIFNETMASK SIOCGIFINDEX
        IFF_UP RTF_UP RTF_GATEWAY
        AT_FDCWD RENAME_NOREPLACE CLONE_NEWNET
        SIGKILL SIGTERM SIGSTOP
    }

    const _: () = {
        assert!(INOTIFY_ADD_WATCH == libc::SYS_inotify_add_watch);
        assert!(INOTIFY_INIT1 == libc::SYS_inotify_init1);
        assert!(RENAMEAT2 == libc::SYS_renameat2);
        assert!(SETFSGID == libc::SYS_setfsgid);
        assert!(SETFSUID == libc::SYS_setfsuid);
        assert!(UNSHARE == libc::SYS_unshare);
        assert!(PIDFD_OPEN == libc::SYS_pidfd_open);
        assert!(PIDFD_GETFD == libc::SYS_pidfd_getfd);
        assert!(HOST_CID == libc::VMADDR_CID_HOST);
        assert!(crate::MS_NOSUID == MS_NOSUID && crate::MS_NODEV == MS_NODEV);
        assert!(crate::MS_NOEXEC == libc::MS_NOEXEC);
    };

    layouts! {
        InterfaceRequest ifreq { name ifr_name data ifr_ifru }
        RouteEntry rtentry {
            destination rt_dst gateway rt_gateway mask rt_genmask flags rt_flags
            metric rt_metric device rt_dev mtu rt_mtu window rt_window irtt rt_irtt
        }
        Ipv6Request in6_ifreq { address ifr6_addr prefix ifr6_prefixlen index ifr6_ifindex }
        // `libc` keeps the fields of this one private.
        Ipv6Route in6_rtmsg {}
        VsockAddress sockaddr_vm { family svm_family port svm_port cid svm_cid }
        // `libc` keeps `nl_pad` private; size and the other fields fix it.
        NetlinkAddress sockaddr_nl { family nl_family pid nl_pid groups nl_groups }
        WindowSize winsize { rows ws_row columns ws_col x_pixels ws_xpixel y_pixels ws_ypixel }
        PollFd pollfd { fd fd events events revents revents }
        Timex timex { modes modes seconds time }
    }

    const _: () = assert!(offset_of!(Timex, microseconds) == offset_of!(libc::timex, time.tv_usec));

    // `Watch::changes` and `ipv4_address` lay these out as bytes.
    const _: () = {
        assert!(size_of::<libc::inotify_event>() == 16);
        assert!(offset_of!(libc::inotify_event, wd) == 0);
        assert!(offset_of!(libc::inotify_event, mask) == 4);
        assert!(offset_of!(libc::inotify_event, len) == 12);
        assert!(size_of::<libc::sockaddr_in>() == 16);
        assert!(offset_of!(libc::sockaddr_in, sin_family) == 0);
        assert!(offset_of!(libc::sockaddr_in, sin_addr) == 4);
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_os = "linux")]
    use std::{io::Write, process::Stdio};

    #[cfg(target_os = "linux")]
    #[test]
    fn a_process_started_after_the_look_is_killed_with_its_tree() {
        const LASTS: Duration = Duration::from_secs(60);
        let lasts = LASTS.as_secs();
        let script = format!("sh -c 'echo; read go; sleep {lasts} & echo; wait'; :");
        // Another test's `spawn` reaps any child of this process, so only a
        // child that `spawn` started is sure to get its status.
        let (mut root, ended) = spawn(
            Command::new("sh")
                .args(["-c", &script])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped()),
        )
        .unwrap();
        let mut go = root.stdin.take();
        let mut output = root.stdout.take().unwrap();
        let start = Instant::now();
        output.read_exact(&mut [0]).unwrap();
        let mut tree = vec![root.id()];
        assert!(!is_stopped(root.id()));
        kill_tree_among(root.id(), start + LASTS, || {
            assert!(tree.iter().all(|pid| is_stopped(*pid)), "{tree:?}");
            let found = processes();
            tree.extend(beneath(&tree, &found).iter().map(|[own, _, _]| own));
            // The first look is over, and only now does the tree grow.
            if let Some(mut go) = go.take() {
                go.write_all(b"\n").unwrap();
                output.read_exact(&mut [0]).unwrap();
            }
            found
        });
        ended.recv().unwrap().unwrap();
        // What the tree started holds this open until it ends.
        output.read_to_end(&mut Vec::new()).unwrap();
        let took = start.elapsed();
        assert!(took < LASTS, "{took:?}");
    }

    #[test]
    fn a_step_back_takes_whole_seconds_and_adds_the_rest() {
        for (step, seconds, microseconds) in [
            (0, 0, 0),
            (2_600_001, 2, 600_001),
            (-1, -1, 999_999),
            (-1_250_000, -2, 750_000),
        ] {
            let change = Timex::adding(step);
            assert_eq!(change.modes, ADJ_SETOFFSET);
            assert_eq!(
                (change.seconds, change.microseconds),
                (seconds, microseconds),
                "{step}"
            );
        }
    }

    #[test]
    fn shared_tmpfs_dirs_map_tmp_and_dev_shm_alone() {
        assert_eq!(shared_tmpfs_dir(Path::new("/tmp")), Some("tmp"));
        assert_eq!(shared_tmpfs_dir(Path::new("/dev/shm")), Some("shm"));
        assert_eq!(shared_tmpfs_dir(Path::new("/dev/pts")), None);
        assert_eq!(shared_tmpfs_dir(Path::new("/dev")), None);
        assert_eq!(shared_tmpfs_dir(Path::new("/proc")), None);
        assert_eq!(shared_tmpfs_dir(Path::new("/sys")), None);
        assert_eq!(shared_tmpfs_dir(Path::new("/")), None);
    }

    #[test]
    fn dev_shm_follows_dev_and_shares_tmp_mount_shape() {
        let dev = MOUNTS.iter().position(|m| m.target == c"/dev").unwrap();
        let shm = MOUNTS.iter().position(|m| m.target == c"/dev/shm").unwrap();
        assert!(shm > dev, "/dev must mount before /dev/shm");
        let shared: Vec<_> = MOUNTS
            .iter()
            .filter(|m| shared_tmpfs_dir(path(m.target)).is_some())
            .collect();
        assert_eq!(shared.len(), 2);
        for mount in shared {
            assert_eq!(mount.fstype, c"tmpfs");
            assert_eq!(mount.flags, MS_NOSUID | MS_NODEV);
            assert_eq!(mount.data, c"mode=1777");
        }
    }

    #[test]
    fn dev_pts_follows_dev_and_moves_with_it() {
        let dev = MOUNTS.iter().position(|m| m.target == c"/dev").unwrap();
        let pts = MOUNTS.iter().position(|m| m.target == c"/dev/pts").unwrap();
        assert!(pts > dev, "/dev must mount before /dev/pts");
        assert_eq!(MOUNTS[pts].source, c"devpts");
        assert_eq!(MOUNTS[pts].fstype, c"devpts");
        assert_eq!(MOUNTS[pts].flags, MS_NOSUID | crate::MS_NOEXEC);
        assert_eq!(MOUNTS[pts].data, c"mode=0620,ptmxmode=0666");

        assert_eq!(stack_mount(Path::new("/proc")), StackMount::Move);
        assert_eq!(stack_mount(Path::new("/sys")), StackMount::Move);
        assert_eq!(stack_mount(Path::new("/dev")), StackMount::Move);
        assert_eq!(
            stack_mount(Path::new("/dev/pts")),
            StackMount::MovedWithParent
        );
        assert_eq!(
            stack_mount(Path::new("/dev/shm")),
            StackMount::SharedTmpfs("shm")
        );
        assert_eq!(
            stack_mount(Path::new("/tmp")),
            StackMount::SharedTmpfs("tmp")
        );
        assert_eq!(stack_mount(Path::new("/dev2")), StackMount::Move);
        assert_eq!(stack_mount(Path::new("/tmp/sub")), StackMount::Move);
    }

    #[test]
    fn online_blocks_counts_blocks_from_any_index_and_ignores_other_entries() {
        let dir = env::temp_dir().join(format!("guest-online-blocks-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("memory8")).unwrap();
        fs::create_dir_all(dir.join("memory9")).unwrap();
        fs::create_dir_all(dir.join("memory10")).unwrap();
        fs::create_dir_all(dir.join("memory11")).unwrap();
        fs::create_dir_all(dir.join("memory_other")).unwrap();
        fs::write(dir.join("block_size_bytes"), "8000000\n").unwrap();
        fs::write(dir.join("memory8/online"), "1\n").unwrap();
        fs::write(dir.join("memory9/online"), "1\n").unwrap();
        // Offline block: `state` is written, and since `online` stays "0"
        // here it isn't counted as online.
        fs::write(dir.join("memory10/online"), "0\n").unwrap();
        // `memory11` has no `online` file yet, as mid-hotplug.

        let block_size = 128 << 20;
        let total = online_blocks(&dir, block_size).unwrap();
        assert_eq!(total, 2 * block_size);
        assert_eq!(
            fs::read_to_string(dir.join("memory10/state")).unwrap(),
            "online"
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
