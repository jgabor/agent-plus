//! Every check that needs `/dev/kvm` lives in this package, so that T0 can
//! leave them out.
//!
//! Its tests read `crates/t1/`.

use std::io::{self, ErrorKind};
#[cfg(target_os = "linux")]
use std::net::Ipv4Addr;
use std::net::{TcpListener, UdpSocket};
#[cfg(target_os = "linux")]
use std::os::fd::{FromRawFd, OwnedFd};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Mutex, MutexGuard, PoisonError};

#[cfg(not(target_env = "musl"))]
pub mod client;
#[cfg(not(target_env = "musl"))]
pub mod desktop;
pub mod devices;
pub mod guest_binary;
pub mod kernel;
#[cfg(not(target_env = "musl"))]
pub mod network;
#[cfg(not(target_env = "musl"))]
pub mod os;
pub mod remote;
pub mod report;
#[cfg(not(target_env = "musl"))]
pub mod scratch;
#[cfg(not(target_env = "musl"))]
pub mod server;
pub mod started;
pub mod target;
pub mod upstream;

/// Holds the one VM that a process can have on macOS, until it drops, so that
/// the tests of one program take turns. On Linux a process has as many as it
/// likes, and nothing waits.
pub fn one_vm() -> Option<MutexGuard<'static, ()>> {
    static VM: Mutex<()> = Mutex::new(());
    // A test that panicked with its VM dropped it.
    cfg!(target_os = "macos").then(|| VM.lock().unwrap_or_else(PoisonError::into_inner))
}

/// Whether this process has one thread. A filter that a process installs
/// confines every thread of it, so a thread of the test harness would die
/// at its next call that the filter refuses.
pub fn alone() -> bool {
    std::fs::read_dir("/proc/self/task").unwrap().count() == 1
}

/// The local address of each TCP socket that the process `pid` holds and
/// listens on, as `/proc` shows it: the address and the port, in hex, with a
/// colon between. It looks at that process's own sockets, so another
/// program on the same port changes nothing.
pub fn listening(pid: u32) -> Vec<String> {
    let held: Vec<String> = std::fs::read_dir(format!("/proc/{pid}/fd"))
        .unwrap()
        .filter_map(|entry| std::fs::read_link(entry.ok()?.path()).ok())
        .filter_map(|target| {
            let inode = target
                .to_str()?
                .strip_prefix("socket:[")?
                .strip_suffix(']')?;
            Some(inode.to_owned())
        })
        .collect();
    let mut addresses = Vec::new();
    for table in ["tcp", "tcp6"] {
        let table = std::fs::read_to_string(format!("/proc/{pid}/net/{table}")).unwrap();
        for line in table.lines().skip(1) {
            let columns: Vec<&str> = line.split_whitespace().collect();
            if columns[3] == "0A" && held.iter().any(|inode| inode == columns[9]) {
                addresses.push(columns[1].to_owned());
            }
        }
    }
    addresses
}

/// This host's address on its route out, which isn't a loopback address.
pub fn outward_address() -> std::net::Ipv4Addr {
    let socket = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
    socket
        .connect("192.0.2.1:9")
        .expect("this host has a route out");
    match socket.local_addr().unwrap().ip() {
        std::net::IpAddr::V4(address) => address,
        address => panic!("an IPv4 route out, not {address}"),
    }
}

/// A TCP listener on `127.0.0.1` and on `::1`, and a UDP socket on
/// `127.0.0.1`, all on one port.
pub fn one_port() -> (TcpListener, TcpListener, UdpSocket) {
    one_port_after(|| TcpListener::bind("127.0.0.1:0"))
}

/// Binds the rest on the port of the first TCP listener that `first` binds.
/// The kernel promised that port to the first listener alone, so when
/// another socket holds it for one of the rest, this tries another. It keeps
/// each port it skips until it returns, so that it never tries one twice.
fn one_port_after(
    mut first: impl FnMut() -> io::Result<TcpListener>,
) -> (TcpListener, TcpListener, UdpSocket) {
    let mut skipped = Vec::new();
    for _ in 0..100 {
        let tcp4 = first().unwrap();
        let port = tcp4.local_addr().unwrap().port();
        let rest = TcpListener::bind(("::1", port))
            .and_then(|tcp6| Ok((tcp6, UdpSocket::bind(("127.0.0.1", port))?)));
        match rest {
            Ok((tcp6, udp4)) => return (tcp4, tcp6, udp4),
            Err(error) if error.kind() == ErrorKind::AddrInUse => skipped.push(tcp4),
            Err(error) => panic!("binding port {port}: {error}"),
        }
    }
    panic!("another socket held each of {} ports", skipped.len());
}

/// A socket bound to `port` on the host's loopback, or to a free port for
/// 0, and its port. It doesn't listen. A bind to port 0, or a connection
/// out, never gets a port that it holds. A shared socket sets
/// `SO_REUSEADDR`, so `ap`'s listener, which sets it too, can bind the port
/// while the socket holds it. A socket that isn't shared binds no port that
/// another socket holds, and no other socket can bind its port.
#[cfg(target_os = "linux")]
pub fn reserve(port: u16, shared: bool) -> io::Result<(OwnedFd, u16)> {
    // SAFETY: a plain call, whose result is checked.
    let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
    assert!(fd >= 0, "{}", io::Error::last_os_error());
    // SAFETY: `fd` is new, and nothing else owns it.
    let socket = unsafe { OwnedFd::from_raw_fd(fd) };
    let on = libc::c_int::from(shared);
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
    assert_eq!(set, 0, "{}", io::Error::last_os_error());
    let mut address = libc::sockaddr_in {
        sin_family: libc::AF_INET as libc::sa_family_t,
        sin_port: port.to_be(),
        sin_addr: libc::in_addr {
            s_addr: u32::from(Ipv4Addr::LOCALHOST).to_be(),
        },
        sin_zero: [0; 8],
    };
    let mut size = size_of::<libc::sockaddr_in>() as libc::socklen_t;
    // SAFETY: `address` holds `size` bytes of a socket address.
    if unsafe { libc::bind(fd, (&raw const address).cast(), size) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `address` has room for the `size` bytes of an IPv4 address.
    let named = unsafe { libc::getsockname(fd, (&raw mut address).cast(), &raw mut size) };
    assert_eq!(named, 0, "{}", io::Error::last_os_error());
    Ok((socket, u16::from_be(address.sin_port)))
}

/// A pixel, as red, green, and blue in the low 24 bits, that differs from its
/// neighbours in every channel, so that a pixel out of place, a row out of
/// step, or channels in the wrong order all show.
pub fn pattern(x: u32, y: u32) -> u32 {
    (x.wrapping_mul(0x9e37_79b9) ^ y.wrapping_mul(0x85eb_ca6b)) & 0x00ff_ffff
}

/// The value of `name` in a line of `name=value` words, which spaces or
/// commas separate.
pub fn value(line: &str, name: &str) -> usize {
    line.split([' ', ',', '\n'])
        .find_map(|word| word.strip_prefix(name)?.strip_prefix('='))
        .and_then(|value| value.parse().ok())
        .unwrap_or_else(|| panic!("no {name} in {line:?}"))
}

/// The screen as the VMM keeps it, red, green, and blue, with [`pattern`]
/// in a window of `width` by `height` at the top left corner, and black
/// around it.
pub fn screen_with_window(width: u32, height: u32) -> Vec<u8> {
    let mut screen = Vec::new();
    for y in 0..vmm::gpu::HEIGHT {
        for x in 0..vmm::gpu::WIDTH {
            let [blue, green, red, _] = match x < width && y < height {
                true => pattern(x, y).to_le_bytes(),
                false => [0; 4],
            };
            screen.extend([red, green, blue]);
        }
    }
    screen
}

/// Where the screen `seen` first differs from `expected`, as x and y.
pub fn first_difference(seen: &[u8], expected: &[u8]) -> Option<(usize, usize)> {
    first_difference_in(seen, expected, vmm::gpu::WIDTH)
}

/// Where `seen` first differs from `expected`, as x and y, each red, green,
/// and blue, in rows of `width` pixels.
pub fn first_difference_in(seen: &[u8], expected: &[u8], width: u32) -> Option<(usize, usize)> {
    assert_eq!(seen.len(), expected.len());
    let at = (seen.iter().zip(expected)).position(|(seen, drawn)| seen != drawn)?;
    let width = width as usize;
    Some((at / 3 % width, at / 3 / width))
}

/// The IDs of the processes whose command lines, each argument followed by
/// a NUL, `matches` takes. A probe in the guest reads them.
pub fn processes(matches: impl Fn(&[u8]) -> bool) -> Vec<i32> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir("/proc").unwrap() {
        let entry = entry.unwrap();
        let Some(pid) = entry.file_name().to_str().and_then(|pid| pid.parse().ok()) else {
            continue;
        };
        // A process that ended meanwhile has no command line.
        let Ok(line) = std::fs::read(entry.path().join("cmdline")) else {
            continue;
        };
        if matches(&line) {
            found.push(pid);
        }
    }
    found
}

/// The IDs of the processes that run the compositor that the kernel
/// command line names. A probe in the guest reads them.
pub fn compositors() -> Vec<i32> {
    let compositor = guest::linux::compositor().unwrap().expect("a desktop");
    let compositor = compositor.as_os_str().as_encoded_bytes();
    processes(|line| line.split(|byte| *byte == 0).next() == Some(compositor))
}

/// Makes a FIFO at `path`, unless another program made it first. A probe
/// in the guest reads there what other programs in the guest write.
pub fn make_fifo(path: &str) {
    let path = std::ffi::CString::new(path).unwrap();
    // SAFETY: the path is a C string that outlives the call.
    if unsafe { libc::mkfifo(path.as_ptr(), 0o600) } != 0 {
        let error = io::Error::last_os_error();
        assert_eq!(error.kind(), ErrorKind::AlreadyExists, "{error}");
    }
}

/// Whether the process `pid` runs: whether it exists, and any of its
/// threads hasn't exited. Its first thread reads as exited as soon as it
/// exits, while the others can still be exiting, and holding the process's
/// files and their locks.
#[cfg(target_os = "linux")]
pub fn running(pid: u32) -> bool {
    let tasks = std::fs::read_dir(format!("/proc/{pid}/task"));
    tasks.into_iter().flatten().flatten().any(|task| {
        std::fs::read_to_string(task.path().join("stat")).is_ok_and(|stat| alive(&stat))
    })
}

/// Whether the process `pid` runs: whether it exists, and doesn't wait to be
/// reaped.
#[cfg(target_os = "macos")]
pub fn running(pid: u32) -> bool {
    started::info(pid).is_some_and(|info| info.pbi_status != libc::SZOMB)
}

/// Whether macOS's sandbox denies `pid` all that the floors say: to start a
/// process or a program, to use the network, and to read or write a host
/// file. A sandbox holds every thread of its process.
#[cfg(target_os = "macos")]
pub fn sandboxed(pid: u32) -> bool {
    use std::ffi::{c_char, c_int};

    unsafe extern "C" {
        /// Whether macOS's sandbox denies `pid` this operation. Another
        /// process may ask.
        fn sandbox_check(pid: c_int, operation: *const c_char, filter: c_int, ...) -> c_int;
    }
    [
        c"process-fork",
        c"process-exec*",
        c"network-outbound",
        c"network-bind",
        c"file-read-data",
        c"file-write-data",
    ]
    .iter()
    // SAFETY: the operation is a C string that outlives the call, and with no
    // filter, the call reads no more arguments.
    .all(|operation| unsafe { sandbox_check(pid as c_int, operation.as_ptr(), 0) } == 1)
}

/// Whether a thread whose `/proc` stat line reads `stat` hasn't exited.
/// One that has is a zombie, `Z`, until it is reaped, and then dead, `X`,
/// until the kernel releases it.
#[cfg(target_os = "linux")]
fn alive(stat: &str) -> bool {
    stat.rsplit_once(") ")
        .and_then(|(_, rest)| rest.chars().next())
        .is_some_and(|state| !matches!(state, 'Z' | 'X'))
}

/// `online=<bytes> total=<bytes>`: the memory in the guest's blocks that
/// are online, and the kernel's `MemTotal`. A probe in the guest reads it.
pub fn memory() -> io::Result<String> {
    let size = guest::linux::memory_block_size()?;
    let mut online = 0;
    for entry in std::fs::read_dir("/sys/devices/system/memory")? {
        let path = entry?.path();
        let is_block = (path.file_name().and_then(|name| name.to_str()))
            .is_some_and(|name| name.starts_with("memory"));
        if is_block && std::fs::read_to_string(path.join("online"))?.trim() == "1" {
            online += size;
        }
    }
    let meminfo = std::fs::read_to_string("/proc/meminfo")?;
    let total = meminfo
        .lines()
        .find_map(|line| line.strip_prefix("MemTotal:"))
        .and_then(|rest| rest.trim().strip_suffix(" kB"))
        .and_then(|kib| kib.trim().parse::<u64>().ok())
        .ok_or_else(|| io::Error::other("no MemTotal"))?;
    Ok(format!("online={online} total={}", total * 1024))
}

/// The value of `key` in a `pin.toml`, at its top level for no `table`, or
/// in the table named `table`.
fn pinned_in(pin: &'static str, table: Option<&str>, key: &str) -> &'static str {
    let mut current = None;
    pin.lines()
        .find_map(|line| {
            if let Some(name) = line
                .strip_prefix('[')
                .and_then(|rest| rest.strip_suffix(']'))
            {
                current = Some(name);
                return None;
            }
            let (name, value) = line.split_once(" = ")?;
            (current == table && name == key).then(|| value.trim_matches('"'))
        })
        .unwrap_or_else(|| panic!("pin.toml has no {key} in {table:?}"))
}

/// Whether the file at `path` has the SHA-256 digest `digest`.
fn digest_matches(path: &Path, digest: &str) -> bool {
    sha256(path) == digest
}

/// The SHA-256 digest of the file at `path`, in hex.
pub fn sha256(path: &Path) -> String {
    let output = Command::new("sha256sum")
        .arg(path)
        .output()
        .expect("sha256sum should run");
    assert!(output.status.success(), "sha256sum failed on {path:?}");
    String::from_utf8(output.stdout).unwrap()[..64].to_owned()
}

/// Downloads `url` to `output` with `curl`, which holds a fixture's own
/// options, and returns whether it succeeded. GitHub's release asset host
/// answers `618 jwt:expired` for a download link that has expired, and curl
/// doesn't count 618 as transient. So, as `ap` does, this asks for the
/// download again from `url`, which gets a new link, at most 3 more times.
///
/// The `curl` of macOS 27.3.1 exits 0 after a failure when it's given
/// `--retry`, so this also needs the HTTP status to be 200. With that curl,
/// only the file's digest tells that a download was cut short.
pub fn download(mut curl: Command, url: &str, output: &Path) -> bool {
    curl.args(["--fail", "--silent", "--show-error", "--location"])
        .args(["--proto", "=https", "--write-out", "%{http_code}"])
        .arg("--output")
        .arg(output)
        .arg(url)
        .stderr(Stdio::inherit());
    for _ in 0..4 {
        let tried = curl.output().expect("curl should run");
        if tried.stdout != b"618" {
            return tried.status.success() && tried.stdout == b"200";
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Such a path makes each tree's build of a program differ, so the program
    /// never keeps a proof's result.
    #[test]
    fn no_program_is_built_with_a_path_of_its_tree() {
        // In two parts, so that this file doesn't hold it.
        let built_with = ["env!(\"", "CARGO_"].concat();
        let mut left = vec![target::workspace().join("crates/t1")];
        let mut found = Vec::new();
        while let Some(path) = left.pop() {
            if path.is_dir() {
                let entries = std::fs::read_dir(path).unwrap();
                left.extend(entries.map(|entry| entry.unwrap().path()));
            } else if path.extension().is_some_and(|kind| kind == "rs")
                && std::fs::read_to_string(&path)
                    .unwrap()
                    .contains(&built_with)
            {
                found.push(path);
            }
        }
        assert!(found.is_empty(), "use `t1::target` in {found:?}");
    }

    #[test]
    fn one_port_skips_a_port_another_socket_holds() {
        // The first listener's port, which this test holds for UDP too.
        let (first, _taken) = loop {
            let first = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = first.local_addr().unwrap().port();
            if let Ok(taken) = UdpSocket::bind(("127.0.0.1", port)) {
                break (first, taken);
            }
        };
        let port = first.local_addr().unwrap().port();
        let mut first = Some(first);
        let (tcp4, tcp6, udp4) = one_port_after(|| match first.take() {
            Some(first) => Ok(first),
            None => TcpListener::bind("127.0.0.1:0"),
        });
        let chosen = tcp4.local_addr().unwrap().port();
        assert_ne!(chosen, port);
        assert_eq!(tcp6.local_addr().unwrap().port(), chosen);
        assert_eq!(udp4.local_addr().unwrap().port(), chosen);
    }

    /// A check can read a process while another process reaps it: first as
    /// a zombie, and then as dead. Each of those readings says it ended.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_process_that_its_reaper_is_reaping_has_ended() {
        assert!(running(std::process::id()));
        let mut child = started::Started(Command::new("true").spawn().unwrap());
        // SAFETY: all zeroes is a valid `siginfo_t`.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // Until it has exited, and without reaping it.
        // SAFETY: `info` outlives the call, and `waitid` writes nothing else.
        let waited = unsafe {
            libc::waitid(
                libc::P_PID,
                child.0.id(),
                &mut info,
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        assert_eq!(waited, 0, "{}", io::Error::last_os_error());
        assert!(!running(child.0.id()));
        let zombie = std::fs::read_to_string(format!("/proc/{}/stat", child.0.id())).unwrap();
        assert!(!alive(&zombie), "{zombie}");
        // A reaper's wait marks it dead, before the kernel releases it.
        let (command, rest) = zombie.rsplit_once(") ").unwrap();
        assert!(rest.starts_with('Z'), "{zombie}");
        let dead = format!("{command}) X{}", &rest[1..]);
        assert!(!alive(&dead), "{dead}");
        child.0.wait().unwrap();
    }
}
