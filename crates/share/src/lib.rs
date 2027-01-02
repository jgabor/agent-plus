//! The share server: a process of its own, which reaches the host's files
//! for the guest. A run's `rw` shares have one, and its other shares have
//! another.
//!
//! The process that runs the guest can't open a host file, so it relays the
//! guest's FUSE requests here, over a socket made before either process is
//! confined. This process inherits each share's root, opened by the process
//! that starts it, then confines itself: it reaches files only beneath
//! those roots, follows no symlink, can't start a process, refuses every
//! write to an `ro` share, and in an `rw` share refuses the writes
//! [`server`] protects against. In any share, it refuses what the share's
//! [`Rule`]s deny. It writes a copy-on-write share's changes
//! beneath that share's pending directory, and reads the share's root
//! alone. A share of kept state is a pending directory with no root, which
//! the next run's server shows again. One can keep only the names it lists
//! at its root, and write the rest to a pending directory of the run's.
//! Landlock doesn't cover a file's mode or times. A server with an `rw`
//! share changes those, so it holds no other share. A server with none
//! can't change them, and a process of its own, in [`times`], sets the
//! times of the copies in a copy-on-write share
//! or a share of kept state. A server of `rw` shares runs in a user
//! namespace of its own, in [`namespace`], so it can change the mode of a
//! file it can't read. The frames on the socket are the ones
//! [`vmm::fs`] describes. A server with no `rw` share can hold one more
//! file until it exits, such as a run's locked record, so the run stays
//! active until it has answered its last request. Its filter refuses to
//! lock, unlock, or close that file.
//!
//! The process runs on Linux alone. On macOS, [`Server`] answers for `ro` and
//! `rw` shares, and each part that has no macOS equivalent yet has a stand-in,
//! in `macos.rs`, which fails and says so.

mod abi;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "linux")]
mod namespace;
pub mod records;
mod root;
mod server;
mod sys;
#[cfg(target_os = "linux")]
mod times;

#[cfg(target_os = "macos")]
use macos::{landlock, namespace};

use std::ffi::{CString, OsStr, OsString, c_long};
use std::fs::File;
use std::io::{self, Read, Seek, Write};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};

pub use namespace::spawn as spawn_read_write;
pub use root::{Mode, Names, Root, Rule, bare, bare_entry, fold_dir, is_dot_git};
pub use server::{Server, on_vfat, vfat_name};
#[doc(hidden)]
pub use server::{
    serve_as, when_a_copy_moves, when_a_descriptor_syncs, when_a_move_steps, when_a_rule_compares,
    when_a_walk_goes_up, when_a_write_opens, when_git_is_listed,
};
pub use sys::memory_file;

/// The `argv[0]` that `ap` starts the share server with.
pub const PROGRAM: &str = "ap-share-server";
const READ_ONLY: &str = "ro";
const READ_WRITE: &str = "rw";
const COPY_ON_WRITE: &str = "cow";
const STATE: &str = "state";
const OVERLAY: &str = "overlay";
const NAMES: &str = "names";
/// Before a share's mode, names the one file a file share shows.
const FILE: &str = "file";
/// Before a share's mode, and before `file`, names a descriptor of the file
/// that lists its `PERMISSIONS` rules.
const RULES: &str = "rules";
/// Before the shares, names a descriptor the server holds until it exits.
const KEEP: &str = "keep";
const STDIN: i32 = 0;
const STDERR: i32 = 2;

/// A share server that has started, and the VMM's end of its socket.
pub struct Started {
    pub process: Child,
    pub socket: OwnedFd,
}

/// The share servers for a run's shares, once they have started.
pub struct Servers {
    /// Each server: one for the `rw` shares, then one for the others, if
    /// there are any of each.
    pub started: Vec<Started>,
    /// For each share, in share order, the index in `started` of the server
    /// that serves it. A server numbers its shares in the same order.
    pub serving: Vec<usize>,
}

/// Starts `program`, a build of `ap`, as the share servers for `roots`, in
/// share order. Each root's directory is one the caller opened, and so is
/// a copy-on-write share's pending directory, which must be empty. A share
/// of kept state's directory holds what its last server kept. A server
/// serves what the caller checked, and never opens a path itself. Each one
/// starts without the environment variables named in `hidden`, or one that
/// asks Rust for a backtrace, which the server's filter kills it for. The
/// server of shares that aren't `rw`, the only one that keeps pending
/// changes, starts with a copy of `kept`, if there is one, which it holds
/// until it exits. A server of `rw` shares changes modes and times, so it
/// holds nothing but its shares. Each server's standard error is a copy of
/// `stderr`.
/// Each server is killed when the thread that calls this ends, so call it
/// from one that outlives the servers. It starts none on a kernel whose
/// Landlock can't confine one.
pub fn start(
    program: &Path,
    roots: &[Root<BorrowedFd>],
    hidden: &[String],
    kept: Option<BorrowedFd>,
    stderr: BorrowedFd,
) -> io::Result<Servers> {
    start_with(landlock::version(), program, roots, hidden, kept, stderr)
}

/// Starts share servers as [`start`] does, on a kernel whose Landlock has
/// this version, so that a test can give one its kernel doesn't have.
#[doc(hidden)]
pub fn start_with(
    version: c_long,
    program: &Path,
    roots: &[Root<BorrowedFd>],
    hidden: &[String],
    kept: Option<BorrowedFd>,
    stderr: BorrowedFd,
) -> io::Result<Servers> {
    #[cfg(target_os = "macos")]
    if !roots.is_empty() {
        return Err(macos::missing());
    }
    if version < landlock::LEAST && !roots.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "a share or persisted state needs Linux 5.19 or newer with Landlock on",
        ));
    }
    let mut started = Vec::new();
    let mut serving = vec![0; roots.len()];
    for read_write in [true, false] {
        let mut served = Vec::new();
        for (index, root) in roots.iter().enumerate() {
            if matches!(root.mode, Mode::ReadWrite) == read_write {
                serving[index] = started.len();
                served.push(root);
            }
        }
        if !served.is_empty() {
            let kept = kept.filter(|_| !read_write);
            started.push(start_one(
                program, &served, hidden, kept, stderr, read_write,
            )?);
        }
    }
    Ok(Servers { started, serving })
}

/// Starts one share server for `roots`, which are all `rw` shares, as
/// `read_write` says, or none of them.
fn start_one(
    program: &Path,
    roots: &[&Root<BorrowedFd>],
    hidden: &[String],
    kept: Option<BorrowedFd>,
    stderr: BorrowedFd,
    read_write: bool,
) -> io::Result<Started> {
    let (mine, theirs) = UnixStream::pair()?;
    let mut command = Command::new(program);
    // Each root reaches the server as a descriptor it inherits, numbered in
    // its arguments. The copies are made just for it, and closed once it
    // has started.
    let mut inherited = Vec::new();
    if let Some(kept) = kept {
        inherited.push(inheritable(&mut command, kept)?);
    }
    for root in roots {
        if !root.rules.is_empty() {
            let rules = rules_file(&root.rules)?;
            inherited.push(inheritable(&mut command, rules.as_fd())?);
        }
        inherited.push(inheritable(&mut command, root.directory)?);
        match &root.mode {
            Mode::CopyOnWrite(pending) => inherited.push(inheritable(&mut command, *pending)?),
            Mode::Names(names) => inherited.push(inheritable(&mut command, *names.run())?),
            _ => {}
        }
    }
    let mut numbers = inherited.iter().map(|fd| fd.as_raw_fd().to_string());
    for name in hidden {
        command.env_remove(name);
    }
    command.env_remove("RUST_BACKTRACE");
    command.arg0(PROGRAM);
    if kept.is_some() {
        command.arg(KEEP).arg(numbers.next().unwrap_or_default());
    }
    for root in roots {
        let mut next = || numbers.next().unwrap_or_default();
        if !root.rules.is_empty() {
            command.arg(RULES).arg(next());
        }
        if let Some(name) = &root.file {
            command.arg(FILE).arg(OsStr::from_bytes(name.as_bytes()));
        }
        match &root.mode {
            Mode::ReadOnly => command.arg(READ_ONLY).arg(next()),
            Mode::ReadWrite => command.arg(READ_WRITE).arg(next()),
            Mode::CopyOnWrite(_) => command.arg(COPY_ON_WRITE).arg(next()).arg(next()),
            Mode::State => command.arg(STATE).arg(next()),
            Mode::Overlay(work) => {
                (command.arg(OVERLAY).arg(next())).arg(OsStr::from_bytes(work.as_bytes()))
            }
            // No name holds a `/`, so the names are one argument.
            Mode::Names(names) => {
                let names = names.names().iter().map(|name| name.as_bytes());
                let names = names.collect::<Vec<_>>().join(&b'/');
                (command.arg(NAMES).arg(next()).arg(next())).arg(OsStr::from_bytes(&names))
            }
        };
    }
    (command.stdin(OwnedFd::from(theirs)).stdout(Stdio::null()))
        .stderr(stderr.try_clone_to_owned()?);
    die_with_this_thread(&mut command);
    let process = match read_write {
        true => namespace::spawn(&mut command)?,
        false => command.spawn()?,
    };
    drop(inherited);
    Ok(Started {
        process,
        socket: OwnedFd::from(mine),
    })
}

/// A file in memory that lists `rules`, to read from its start. A share can
/// have more of them than Linux lets the arguments of a program hold.
fn rules_file(rules: &[Rule]) -> io::Result<File> {
    let mut file = sys::memory_file(c"rules", 0, 0)?;
    file.write_all(&Rule::list(rules))?;
    file.rewind()?;
    Ok(file)
}

/// Makes the program that `command` starts end when the thread that starts
/// it does, so a server that ignores the end of its socket still can't
/// outlive `ap run`. A server that would start after that thread ended
/// doesn't start.
#[cfg(target_os = "linux")]
fn die_with_this_thread(command: &mut Command) {
    let parent = std::process::id();
    // SAFETY: the closure runs in the forked child, and makes only system
    // calls that take and return plain integers.
    unsafe {
        command.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL as libc::c_ulong) != 0 {
                return Err(io::Error::last_os_error());
            }
            match u32::try_from(libc::getppid()) == Ok(parent) {
                true => Ok(()),
                false => Err(io::Error::from_raw_os_error(libc::ESRCH)),
            }
        });
    }
}

/// macOS has no `PR_SET_PDEATHSIG`, and no stand-in for it yet.
#[cfg(target_os = "macos")]
fn die_with_this_thread(_command: &mut Command) {}

/// A copy of `fd` that the program `command` starts inherits, numbered
/// past standard error. The copy closes when any other program starts, so
/// one that another thread starts at the same time doesn't inherit it.
/// Only the process that becomes `command`'s program keeps it, from its
/// fork through its exec. Keep the copy until `command` has started, and
/// drop it just after.
pub fn inheritable(command: &mut Command, fd: BorrowedFd) -> io::Result<OwnedFd> {
    // SAFETY: `F_DUPFD_CLOEXEC` takes an open descriptor and returns a new
    // one.
    let copy = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, STDERR + 1) };
    if copy < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the closure runs in the forked child, and makes one system
    // call that takes and returns plain integers.
    unsafe {
        command.pre_exec(move || match libc::fcntl(copy, libc::F_SETFD, 0) {
            -1 => Err(io::Error::last_os_error()),
            _ => Ok(()),
        });
    }
    // SAFETY: the descriptor is new, and nothing else owns it.
    Ok(unsafe { OwnedFd::from_raw_fd(copy) })
}

/// Holds back, on this thread and in what it starts, the signals by which
/// job control stops a process, or lets them through again, as `how` says:
/// `SIG_BLOCK` or `SIG_UNBLOCK`. A stop that comes while they are held back
/// takes effect once they are let through.
pub fn job_control(how: i32) {
    // SAFETY: `set` is a valid `sigset_t` once emptied, and outlives each
    // call. A mask that changes only these signals can't fail.
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for signal in [libc::SIGTSTP, libc::SIGTTIN, libc::SIGTTOU] {
            libc::sigaddset(&mut set, signal);
        }
        libc::pthread_sigmask(how, &set, std::ptr::null_mut());
    }
}

/// The share server's process: `args` are a mode and the number of an
/// inherited descriptor of a root directory for each share, and for a
/// copy-on-write share the number of its pending directory's after it. A
/// share of kept state is `state` and its directory's number. One that
/// holds an overlay's upper layer is `overlay`, its directory's number, and
/// the name of the directory in it that overlayfs works in. One that
/// keeps only some names is `names`, its directory's number, the run's
/// directory's, and the names, joined by `/`. A file share
/// has `file` and the file's name before its mode. The shares are all
/// `rw`, or none of them are. Before them, `keep` and the number of
/// another inherited descriptor name one it holds until it exits, so that a
/// lock on that file outlives its last answer. A server of `rw` shares
/// refuses it. Before a share's mode, and before `file`, `rules` and the
/// number of another inherited descriptor name the file that lists the
/// share's `PERMISSIONS` rules, as [`Rule::list`] does. It serves requests
/// from its standard input, a socket, until the VMM hangs up, and returns
/// the status to exit with.
pub fn main(args: &[OsString]) -> u8 {
    match run(args) {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("ap: the share server stopped: {error}");
            1
        }
    }
}

fn run(args: &[OsString]) -> io::Result<()> {
    // Never closed, so its number is never another file's, which the filter
    // would refuse to lock or close.
    let (kept, args) = match args {
        [keep, fd, rest @ ..] if keep == KEEP => (Some(open_kept(fd)?), rest),
        _ => (None, args),
    };
    let roots = open_roots(args, kept)?;
    let read_write = |root: &Root| matches!(root.mode, Mode::ReadWrite);
    if roots.iter().any(read_write) && !roots.iter().all(read_write) {
        return Err(io::Error::other(
            "an `rw` share needs a share server of its own",
        ));
    }
    if roots.iter().all(read_write) {
        if kept.is_some() {
            return Err(io::Error::other(
                "a server of `rw` shares keeps nothing but its shares",
            ));
        }
        namespace::lower()?;
    }
    // Before the server copies your `.git`, which can go deep.
    raise_descriptor_limit();
    let mut server = Server::new(roots)?;
    confine(&server, kept)?;
    // SAFETY: standard input is the socket `start` passed, and nothing else
    // in this process owns it.
    let mut socket = File::from(unsafe { OwnedFd::from_raw_fd(STDIN) });
    serve(&mut socket, &mut server)
}

/// Confines this process to what `server` needs, and the file `kept`.
#[cfg(target_os = "linux")]
fn confine(server: &Server, kept: Option<RawFd>) -> io::Result<()> {
    landlock::restrict(&server.access())?;
    vmm::confine::confine_share_server(STDIN, server.changes(), &server.times(), kept)
}

/// Nothing confines a process on macOS yet, so none serves.
#[cfg(target_os = "macos")]
fn confine(_server: &Server, _kept: Option<RawFd>) -> io::Result<()> {
    Err(macos::missing())
}

/// The descriptor that `keep` names, which must be open and past standard
/// error.
fn open_kept(arg: &OsString) -> io::Result<RawFd> {
    let fd = (arg.to_str())
        .and_then(|fd| fd.parse::<i32>().ok())
        .filter(|fd| *fd > STDERR)
        .ok_or_else(|| io::Error::other("`keep` takes a descriptor"))?;
    // SAFETY: this call takes and returns plain integers.
    if unsafe { libc::fcntl(fd, libc::F_GETFD) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(fd)
}

fn open_roots(args: &[OsString], kept: Option<RawFd>) -> io::Result<Vec<Root>> {
    let usage = || {
        io::Error::other(
            "usage: ap-share-server [keep descriptor] ([rules descriptor] [file name] ((ro | rw) descriptor | cow descriptor descriptor) | state descriptor | overlay descriptor work | names descriptor descriptor names)...",
        )
    };
    let mut taken: Vec<i32> = kept.into_iter().collect();
    let mut take = |arg: Option<&OsString>, kind| -> io::Result<OwnedFd> {
        let fd = (arg.and_then(|arg| arg.to_str()))
            .and_then(|fd| fd.parse::<i32>().ok())
            .filter(|fd| *fd > STDERR)
            .ok_or_else(usage)?;
        // A descriptor named twice would be owned twice.
        if taken.contains(&fd) {
            return Err(usage());
        }
        // SAFETY: this call takes and returns plain integers.
        if unsafe { libc::fcntl(fd, libc::F_GETFD) } < 0 {
            return Err(io::Error::last_os_error());
        }
        taken.push(fd);
        // SAFETY: the descriptor is open, `start` passed it for this
        // process alone, and nothing else here owns it.
        let opened = unsafe { OwnedFd::from_raw_fd(fd) };
        let stat = sys::fstat(opened.as_fd())?;
        if stat.st_mode & abi::S_IFMT != kind {
            let kind = match kind {
                abi::S_IFDIR => "directory",
                _ => "file",
            };
            return Err(io::Error::other(format!("descriptor {fd} isn't a {kind}")));
        }
        Ok(opened)
    };
    let mut roots = Vec::new();
    let mut args = args.iter();
    while let Some(mut mode) = args.next() {
        let mut rules = Vec::new();
        if mode == RULES {
            let mut list = Vec::new();
            File::from(take(args.next(), abi::S_IFREG)?).read_to_end(&mut list)?;
            rules =
                Rule::read_list(&list).ok_or_else(|| io::Error::other("a rule is malformed"))?;
            mode = args.next().ok_or_else(usage)?;
        }
        let mut file = None;
        if mode == FILE {
            let name = args.next().ok_or_else(usage)?;
            file = Some(CString::new(name.as_bytes()).map_err(|_| usage())?);
            mode = args.next().ok_or_else(usage)?;
        }
        let directory = take(args.next(), abi::S_IFDIR)?;
        let mode = match mode.to_str() {
            Some(READ_ONLY) => Mode::ReadOnly,
            Some(READ_WRITE) => Mode::ReadWrite,
            Some(COPY_ON_WRITE) => Mode::CopyOnWrite(take(args.next(), abi::S_IFDIR)?),
            Some(STATE) => Mode::State,
            Some(OVERLAY) => {
                let work = args.next().ok_or_else(usage)?.as_bytes();
                Mode::Overlay(CString::new(work).map_err(|_| usage())?)
            }
            Some(NAMES) => {
                let run = take(args.next(), abi::S_IFDIR)?;
                // No names is an empty argument, and `Names` refuses an
                // empty name anywhere else.
                let names = match args.next().ok_or_else(usage)?.as_bytes() {
                    b"" => Vec::new(),
                    names => names.split(|&byte| byte == b'/').collect(),
                };
                let names = names.into_iter();
                let names = names.map(|name| CString::new(name).map_err(|_| usage()));
                Mode::Names(Names::new(names.collect::<io::Result<_>>()?, run)?)
            }
            _ => return Err(usage()),
        };
        roots.push(Root {
            directory,
            file,
            mode,
            rules,
        });
    }
    if roots.is_empty() {
        return Err(usage());
    }
    Ok(roots)
}

/// Raises this process's soft limit on open files to its hard limit, for a
/// process whose guest decides how many descriptors it holds: the share
/// server has one for each file the guest looks up, and the network process
/// one for each flow. The limit is the whole process's, so a test that
/// serves on a thread raises it too.
pub fn raise_descriptor_limit() {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: both calls read or write only `limit`.
    unsafe {
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) == 0 {
            limit.rlim_cur = limit.rlim_max;
            libc::setrlimit(libc::RLIMIT_NOFILE, &limit);
        }
    }
}

/// Answers each frame on `socket` until it closes, and then syncs what the
/// records of the copy-on-write shares need, even if the VMM hung up on an
/// answer.
pub fn serve(socket: &mut (impl Read + Write), server: &mut Server) -> io::Result<()> {
    let answered = answer_each(socket, server);
    let synced = server.sync_records();
    // A socket that fails says only that the VMM is gone.
    synced.and(answered)
}

fn answer_each(socket: &mut (impl Read + Write), server: &mut Server) -> io::Result<()> {
    loop {
        let mut header = [0; 8];
        match socket.read_exact(&mut header) {
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
            result => result?,
        }
        let len = u32::from_le_bytes([header[0], header[1], header[2], header[3]]) as usize;
        let share = u32::from_le_bytes([header[4], header[5], header[6], header[7]]);
        if len > vmm::fs::MAX_FRAME {
            return Err(io::Error::other("a request is too long"));
        }
        let mut request = vec![0; len];
        socket.read_exact(&mut request)?;
        let answer = server.answer(share, &request);
        let mut frame = (answer.len() as u32).to_le_bytes().to_vec();
        frame.extend(answer);
        socket.write_all(&frame)?;
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    /// What the share server's panic says.
    const PANIC: &str = "a confined share server panicked";

    /// The processes that [`a_share_server_panics_under_rust_backtrace`]
    /// starts. They run before the test harness, so that each is its
    /// process's only thread, as the share server is in `ap`.
    #[used]
    #[unsafe(link_section = ".init_array")]
    static PANICKING_PROCESS: extern "C" fn() = panicking_process;

    extern "C" fn panicking_process() {
        if vmm::confine::panics_with(PANIC) {
            vmm::confine::own_process(|| match vmm::confine::started_as(PROGRAM) {
                true => panicking_server(),
                false => starting_server(),
            });
        }
    }

    /// Starts this program as `ap run` starts the server of an `ro` share,
    /// and returns the status it exits with, or 128 and the signal that
    /// killed it, as a shell says.
    fn starting_server() -> i32 {
        let program = std::env::current_exe().unwrap();
        let directory = File::open("/").unwrap();
        let root = Root::new(directory.as_fd(), Mode::ReadOnly);
        let mut servers = start(&program, &[root], &[], None, io::stderr().as_fd()).unwrap();
        vmm::confine::shell_status(servers.started[0].process.wait().unwrap())
    }

    /// Confines this process as the share server does, and panics.
    fn panicking_server() -> i32 {
        vmm::confine::confine_share_server(STDIN, vmm::confine::Changes::Nothing, &[], None)
            .unwrap();
        vmm::confine::panic_status(PANIC)
    }

    /// A backtrace makes calls that the share server's filter kills it
    /// for, such as one that opens this program's file. This starts this
    /// program again, with `RUST_BACKTRACE` set, and that process starts a
    /// share server as `ap run` does, which confines itself and panics.
    #[test]
    fn a_share_server_panics_under_rust_backtrace() {
        vmm::confine::check_panic(PANIC, true);
    }
}
