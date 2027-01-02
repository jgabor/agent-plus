//! Confines this process to the system calls that running a guest needs, with
//! a seccomp filter on every thread. Anything else kills the process, so code
//! a guest got running in the VMM gets no second try.
//!
//! What is left can't start a process or a program, or reach a host file:
//! every call that takes a path is missing, and memory can be mapped only
//! anonymously, so a file left open can't be read either. The exceptions are
//! the descriptors the caller names, which may be read, at an offset or not,
//! and nothing else. None of the memory it maps may run, so that code can't
//! write more code and run it.
//! Calls that could reach past this process are narrowed by their arguments,
//! as the kernel reads them.
//!
//! The share server, which reaches a run's shared files for its guest, has a
//! filter of its own, in [`confine_share_server`], and so does the process
//! that sets the times of a copy-on-write share's copies, in
//! [`share_times_filter`]. The network process, which runs the guest's
//! network, has one in [`confine_network`], or in
//! [`confine_network_connecting`] once it may connect out.
//!
//! macOS has no seccomp. There, [`confine`], [`confine_network`], and
//! [`confine_network_connecting`] put the process in macOS's sandbox, which
//! refuses what it doesn't allow with an error, and the share server and its
//! times process have no profile yet.

#[cfg(target_os = "macos")]
use std::ffi::c_char;
use std::ffi::c_int;
#[cfg(target_os = "linux")]
use std::ffi::{c_long, c_ulong};
use std::io;
use std::os::fd::RawFd;

use crate::sys::{_exit, KVM_IRQ_LINE, KVM_RUN, SIG_IGN, SIGPIPE, signal};

// From <linux/prctl.h>, <linux/seccomp.h>, <linux/filter.h>, and
// <linux/audit.h>.
#[cfg(target_os = "linux")]
const PR_SET_NO_NEW_PRIVS: c_int = 38;
#[cfg(target_os = "linux")]
const RLIMIT_CORE: c_int = 4;
#[cfg(target_os = "linux")]
const SYS_SECCOMP: c_long = 317;
#[cfg(target_os = "linux")]
const SECCOMP_SET_MODE_FILTER: c_ulong = 1;
#[cfg(target_os = "linux")]
const SECCOMP_FILTER_FLAG_TSYNC: c_ulong = 1;
const RET_KILL_PROCESS: u32 = 0x8000_0000;
const RET_ERRNO: u32 = 0x0005_0000;
const RET_ALLOW: u32 = 0x7fff_0000;
const LOAD_WORD: u16 = 0x20;
const JUMP_EQUAL: u16 = 0x15;
const JUMP_AT_LEAST: u16 = 0x35;
const JUMP_SET: u16 = 0x45;
const AND: u16 = 0x54;
const RETURN: u16 = 0x06;
const AUDIT_ARCH_X86_64: u32 = 0xc000_003e;
const X32_SYSCALLS: u32 = 0x4000_0000;
const OFFSET_NR: u32 = 0;
const OFFSET_ARCH: u32 = 4;
const OFFSET_ARGS: u32 = 16;

const ENOSYS: u32 = 38;
const CLONE_THREAD: u32 = 0x0001_0000;
const F_GETFD: u32 = 1;
const F_OFD_GETLK: u32 = 36;
const F_OFD_SETLK: u32 = 37;
const MAP_ANONYMOUS: u32 = 0x20;
const PROT_EXEC: u32 = 4;
const O_ACCMODE: u32 = 3;
const O_TRUNC: u32 = 0o1000;

// x86_64 system call numbers.
const READ: u32 = 0;
const WRITE: u32 = 1;
const CLOSE: u32 = 3;
const MMAP: u32 = 9;
const MPROTECT: u32 = 10;
const MUNMAP: u32 = 11;
const BRK: u32 = 12;
const RT_SIGACTION: u32 = 13;
const RT_SIGPROCMASK: u32 = 14;
const RT_SIGRETURN: u32 = 15;
const IOCTL: u32 = 16;
const SCHED_YIELD: u32 = 24;
const MREMAP: u32 = 25;
const MADVISE: u32 = 28;
const GETPID: u32 = 39;
const CLONE: u32 = 56;
const EXIT: u32 = 60;
const FCNTL: u32 = 72;
const SIGALTSTACK: u32 = 131;
const GETTID: u32 = 186;
const TKILL: u32 = 200;
const FUTEX: u32 = 202;
const SCHED_GETAFFINITY: u32 = 204;
const CLOCK_GETTIME: u32 = 228;
const FSTAT: u32 = 5;
const LSEEK: u32 = 8;
const PREAD64: u32 = 17;
const FSTATFS: u32 = 138;
const GETDENTS64: u32 = 217;
const READLINKAT: u32 = 267;
const OPENAT: u32 = 257;
const NEWFSTATAT: u32 = 262;
const PWRITE64: u32 = 18;
const FLOCK: u32 = 73;
const FSYNC: u32 = 74;
const FDATASYNC: u32 = 75;
const FTRUNCATE: u32 = 77;
const FCHMOD: u32 = 91;
const CAPGET: u32 = 125;
const CAPSET: u32 = 126;
const MKDIRAT: u32 = 258;
const UNLINKAT: u32 = 263;
const LINKAT: u32 = 265;
const SYMLINKAT: u32 = 266;
const UTIMENSAT: u32 = 280;
const FALLOCATE: u32 = 285;
const RENAMEAT2: u32 = 316;
const AT_FDCWD: u32 = -100_i32 as u32;
const STDOUT: u32 = 1;
const STDERR: u32 = 2;
const EXIT_GROUP: u32 = 231;
const TGKILL: u32 = 234;
const SET_ROBUST_LIST: u32 = 273;
const RSEQ: u32 = 334;
const POLL: u32 = 7;
const SOCKET: u32 = 41;
const CONNECT: u32 = 42;
const SENDTO: u32 = 44;
const RECVFROM: u32 = 45;
const SENDMSG: u32 = 46;
const RECVMSG: u32 = 47;
const SHUTDOWN: u32 = 48;
const SETSOCKOPT: u32 = 54;
const GETSOCKOPT: u32 = 55;
const PPOLL: u32 = 271;
const AF_INET: u32 = 2;
const AF_INET6: u32 = 10;
const IPPROTO_TCP: u32 = 6;
const TCP_NODELAY: u32 = 1;
const CLONE3: u32 = 435;
const GETRANDOM: u32 = 318;
const RESTART_SYSCALL: u32 = 219;

/// One BPF instruction, as `struct sock_filter`.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
struct Instruction {
    code: u16,
    if_true: u8,
    if_false: u8,
    value: u32,
}

/// `struct sock_fprog`.
#[cfg(target_os = "linux")]
#[repr(C)]
struct Program {
    len: u16,
    instructions: *const Instruction,
}

/// `struct rlimit`.
#[cfg(target_os = "linux")]
#[repr(C)]
struct Rlimit {
    rlim_cur: c_ulong,
    rlim_max: c_ulong,
}

unsafe extern "C" {
    #[cfg(target_os = "linux")]
    fn prctl(option: c_int, ...) -> c_int;
    #[cfg(target_os = "linux")]
    fn getrlimit(resource: c_int, rlim: *mut Rlimit) -> c_int;
    #[cfg(target_os = "linux")]
    fn setrlimit(resource: c_int, rlim: *const Rlimit) -> c_int;
    #[cfg(target_os = "linux")]
    fn syscall(number: c_long, ...) -> c_long;
    /// Puts this process in a sandbox with the profile that the text of
    /// `profile` describes, when `flags` is 0. Apple marks it deprecated, and
    /// has no other call for a program that isn't an app.
    #[cfg(target_os = "macos")]
    fn sandbox_init(profile: *const c_char, flags: u64, error: *mut *mut c_char) -> c_int;
    #[cfg(target_os = "macos")]
    fn sandbox_free_error(error: *mut c_char);
}

const fn op(code: u16, if_true: u8, if_false: u8, value: u32) -> Instruction {
    Instruction {
        code,
        if_true,
        if_false,
        value,
    }
}

/// What the filter does with one system call. An argument is compared by its
/// low 32 bits. Each one checked here is an `int` or `unsigned int` to the
/// kernel, or a flag word whose low half holds the flag, so those bits are
/// all the kernel reads.
enum Rule {
    Allow(u32),
    /// Allowed when the argument at this index is one of these values.
    AllowIf(u32, u32, Vec<u32>),
    /// Allowed when the argument at this index has every bit of the mask.
    AllowIfSet(u32, u32, u32),
    /// Allowed unless the argument at this index is this value.
    AllowUnless(u32, u32, u32),
    /// Allowed unless either argument at these indexes is this value.
    AllowUnlessEither(u32, [u32; 2], u32),
    /// Allowed unless the argument at the first index is this value, or
    /// the argument at the second has every bit of this mask.
    AllowUnlessOrAllSet(u32, (u32, u32), (u32, u32)),
    /// Allowed when the pointer at this index is null, in both halves.
    AllowIfNull(u32, u32),
    /// Answered with this error, without running it.
    Refuse(u32, u32),
    /// What the rule inside does, unless the argument at this index has a
    /// bit of this mask, which kills.
    UnlessSet(u32, u32, Box<Rule>),
    /// What the rule inside does, when the argument at this index is this
    /// value. Any other value kills.
    When(u32, u32, Box<Rule>),
}

/// The calls that the VMM, its watchdog, and the output relay make while a
/// guest runs, on glibc and musl. `pid` and `tid` are this process's and the
/// vCPU thread's, the only targets the watchdog signals. `readable` are the
/// descriptors that may be read.
#[cfg_attr(
    not(any(target_os = "linux", test)),
    expect(
        dead_code,
        reason = "macOS has no filter, and only tests use this there"
    )
)]
fn rules(pid: u32, tid: u32, readable: &[RawFd]) -> Vec<Rule> {
    use Rule::{Allow, AllowIf, AllowIfSet, Refuse};
    let mut rules = vec![
        AllowIf(IOCTL, 1, vec![KVM_RUN as u32, KVM_IRQ_LINE as u32]),
        Allow(FUTEX),
        Allow(WRITE),
        Allow(MUNMAP),
        Allow(MREMAP),
        Allow(MADVISE),
        Allow(BRK),
        Allow(RT_SIGPROCMASK),
        Allow(RT_SIGACTION),
        Allow(RT_SIGRETURN),
        Allow(SIGALTSTACK),
        Allow(SCHED_YIELD),
        // glibc's allocator counts the CPUs when a thread first allocates.
        Allow(SCHED_GETAFFINITY),
        Allow(CLOCK_GETTIME),
        Allow(GETPID),
        Allow(GETTID),
        Allow(CLOSE),
        AllowIf(FCNTL, 1, vec![F_GETFD]),
        AllowIf(TGKILL, 0, vec![pid]),
        AllowIf(TKILL, 0, vec![tid]),
        // A thread only. `clone3` hides its flags from a filter, so it is
        // refused as missing, and the C library falls back to `clone`.
        AllowIfSet(CLONE, 0, CLONE_THREAD),
        Refuse(CLONE3, ENOSYS),
        Allow(SET_ROBUST_LIST),
        Allow(RSEQ),
        Allow(EXIT),
        Allow(EXIT_GROUP),
    ];
    rules.extend(memory_rules());
    if !readable.is_empty() {
        let readable: Vec<u32> = readable.iter().map(|fd| *fd as u32).collect();
        rules.push(AllowIf(READ, 0, readable.clone()));
        rules.push(AllowIf(PREAD64, 0, readable));
    }
    rules
}

/// What a share server changes once it is confined, each more than the one
/// before.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Changes {
    /// Nothing, for `ro` shares alone.
    Nothing,
    /// Files, but never a mode or a time, for copy-on-write shares, whose
    /// copies' times another process sets.
    Files,
    /// Files, and their modes and times, for `rw` shares alone.
    FilesModesAndTimes,
}

/// The calls the share server makes once it has opened each share's root.
/// It has one thread, so it starts none, and it reads requests from
/// `socket` alone. It opens a file only relative to a descriptor it holds,
/// one name at a time, and the opening code follows no symlink. A filter
/// can't read a name, so Landlock holds the server to the roots too, where
/// the kernel has it. The filter refuses an open that Landlock may not
/// check, as [`open_rule`] says, and `openat2`, whose flags it can't read.
/// A descriptor opened with `O_PATH` takes neither `fchmod` nor
/// `futimens`. It takes and checks locks on the
/// files it holds. As `changes` says, it also changes files: through a
/// descriptor it holds, or by one name in a directory it holds, which
/// Landlock holds to the roots it may change. Landlock doesn't cover a
/// file's mode or times, so only a server with an `rw` share changes those
/// itself, and it holds no other share. Changing a file's times takes no
/// name at all. That server reads and sets its own capabilities, to open a
/// file past its mode just to change the mode or times, and the user
/// namespace it runs in grants that only on the user's own files. Landlock
/// still holds those opens to the roots. It reads the identity of a
/// directory above one it holds by a path of `..` names, which neither the
/// filter nor Landlock checks, and that shows no more than `fstat` after
/// an `O_PATH` open, which Landlock doesn't check either.
/// Only an `rw` share's server makes links, because a copy-on-write share
/// keeps a symlink as a record, and makes no hard link. It asks the
/// processes at `times` to set the times of a copy-on-write share's
/// copies, sending each a message, and reads their answers. A panic says
/// the id of the thread that panicked.
fn share_server_rules(
    socket: RawFd,
    changes: Changes,
    times: &[RawFd],
    kept: Option<RawFd>,
) -> Vec<Rule> {
    use Rule::{Allow, AllowIf, AllowIfNull, AllowUnless, AllowUnlessEither};
    let times: Vec<u32> = times.iter().map(|fd| *fd as u32).collect();
    let read = [vec![socket as u32], times.clone()].concat();
    let mut rules = vec![
        AllowIf(READ, 0, read),
        AllowIf(WRITE, 0, vec![socket as u32, STDERR]),
        open_rule(),
        AllowUnless(READLINKAT, 0, AT_FDCWD),
        AllowUnless(NEWFSTATAT, 0, AT_FDCWD),
        Allow(PREAD64),
        Allow(GETDENTS64),
        Allow(LSEEK),
        Allow(FSTAT),
        Allow(FSTATFS),
        match kept {
            Some(kept) => AllowUnless(CLOSE, 0, kept as u32),
            None => Allow(CLOSE),
        },
        // Rust checks a descriptor this way before it closes it. The rest
        // are locks, which never wait.
        AllowIf(FCNTL, 1, vec![F_GETFD, F_OFD_GETLK, F_OFD_SETLK]),
        match kept {
            Some(kept) => AllowUnless(FLOCK, 0, kept as u32),
            None => Allow(FLOCK),
        },
        Allow(MUNMAP),
        Allow(MREMAP),
        Allow(MADVISE),
        Allow(BRK),
        Allow(FUTEX),
        Allow(RT_SIGPROCMASK),
        Allow(RT_SIGACTION),
        Allow(RT_SIGRETURN),
        Allow(SIGALTSTACK),
        // A panic says which thread panicked.
        Allow(GETTID),
        Allow(EXIT),
        Allow(EXIT_GROUP),
    ];
    rules.extend(memory_rules());
    if !times.is_empty() {
        rules.push(AllowIf(SENDMSG, 0, times));
    }
    if changes != Changes::Nothing {
        rules.extend([
            Allow(PWRITE64),
            Allow(FTRUNCATE),
            Allow(FALLOCATE),
            Allow(FSYNC),
            Allow(FDATASYNC),
            AllowUnless(MKDIRAT, 0, AT_FDCWD),
            AllowUnless(UNLINKAT, 0, AT_FDCWD),
            AllowUnlessEither(RENAMEAT2, [0, 2], AT_FDCWD),
        ]);
    }
    if changes == Changes::FilesModesAndTimes {
        rules.extend([
            AllowUnless(SYMLINKAT, 1, AT_FDCWD),
            AllowUnlessEither(LINKAT, [0, 2], AT_FDCWD),
            Allow(FCHMOD),
            AllowIfNull(UTIMENSAT, 1),
            Allow(CAPGET),
            Allow(CAPSET),
        ]);
    }
    rules
}

/// The calls of the process that sets the times of a copy-on-write share's
/// copies for the share server. It has one thread, and allocates nothing.
/// It reads each message from `socket`, which may carry a file, and writes
/// its answer there. It opens a file beneath the tree, the directory it
/// holds, one name at a time, and changes nothing but a time, through a
/// descriptor. Landlock holds it to the tree for reading, and as for the
/// share server, the filter keeps to [`open_rule`] and refuses `openat2`,
/// and a descriptor opened with `O_PATH` takes no `futimens`.
fn share_times_rules(socket: RawFd) -> Vec<Rule> {
    use Rule::{Allow, AllowIf, AllowIfNull};
    vec![
        AllowIf(RECVMSG, 0, vec![socket as u32]),
        AllowIf(WRITE, 0, vec![socket as u32]),
        open_rule(),
        AllowIfNull(UTIMENSAT, 1),
        Allow(FSTAT),
        Allow(CLOSE),
        AllowIf(FCNTL, 1, vec![F_GETFD]),
        Allow(EXIT),
        Allow(EXIT_GROUP),
    ]
}

/// How the share server and its times process open a file: from a
/// descriptor, and never with flags that Landlock may not check. Access
/// mode 3 asks for neither reading nor writing, so Landlock checks nothing.
/// Before Linux 6.2, it takes an open with `O_TRUNC` that only reads for a
/// read, though the open empties the file. The server truncates through a
/// descriptor that it may write.
fn open_rule() -> Rule {
    let open = Rule::AllowUnlessOrAllSet(OPENAT, (0, AT_FDCWD), (2, O_ACCMODE));
    Rule::UnlessSet(2, O_TRUNC, Box::new(open))
}

/// The calls the network process makes while it passes the guest's frames
/// through its stack. It has one thread, so it starts none. It reads and
/// writes frames on `link`, waits on it, and writes to standard error. A
/// panic there says the id of the thread that panicked. It writes to
/// standard output too, a socket to `ap run`, where it reports what it
/// blocked. It makes no socket, so nothing it does reaches past the link and
/// `ap run`.
#[cfg_attr(
    not(any(target_os = "linux", test)),
    expect(
        dead_code,
        reason = "macOS has no filter, and only tests use this there"
    )
)]
fn network_rules(link: RawFd) -> Vec<Rule> {
    let mut rules = vec![Rule::AllowIf(RECVFROM, 0, vec![link as u32])];
    rules.extend(network_common_rules(link));
    rules
}

/// The calls of [`network_rules`], and those that connect out: it makes
/// internet sockets, and connects, reads, writes, and shuts them. The one
/// option it sets on them is `TCP_NODELAY`. It also draws on the random
/// source, to sign a certificate for a name it decrypts, and for the TLS it
/// speaks. It still can't start a process, or open a file, and the only
/// sockets it can make are IPv4 and IPv6 ones.
#[cfg_attr(
    not(any(target_os = "linux", test)),
    expect(
        dead_code,
        reason = "macOS has no filter, and only tests use this there"
    )
)]
fn network_connecting_rules(link: RawFd) -> Vec<Rule> {
    use Rule::{Allow, AllowIf, When};
    let no_delay = AllowIf(SETSOCKOPT, 2, vec![TCP_NODELAY]);
    let mut rules = vec![
        AllowIf(SOCKET, 0, vec![AF_INET, AF_INET6]),
        Allow(CONNECT),
        Allow(SENDTO),
        Allow(RECVFROM),
        Allow(GETSOCKOPT),
        When(1, IPPROTO_TCP, Box::new(no_delay)),
        Allow(SHUTDOWN),
        Allow(GETRANDOM),
    ];
    rules.extend(network_common_rules(link));
    rules
}

fn network_common_rules(link: RawFd) -> Vec<Rule> {
    use Rule::{Allow, AllowIf};
    let mut rules = vec![
        AllowIf(READ, 0, vec![link as u32]),
        AllowIf(WRITE, 0, vec![link as u32, STDOUT, STDERR]),
        Allow(POLL),
        Allow(PPOLL),
        Allow(CLOCK_GETTIME),
        Allow(CLOSE),
        AllowIf(FCNTL, 1, vec![F_GETFD]),
        Allow(MUNMAP),
        Allow(MREMAP),
        Allow(MADVISE),
        Allow(BRK),
        Allow(FUTEX),
        Allow(RT_SIGPROCMASK),
        Allow(RT_SIGACTION),
        Allow(RT_SIGRETURN),
        Allow(SIGALTSTACK),
        // A panic says which thread panicked.
        Allow(GETTID),
        Allow(EXIT),
        Allow(EXIT_GROUP),
    ];
    rules.extend(memory_rules());
    rules
}

/// How a confined process that maps memory maps it, and changes what it
/// allows. It maps only anonymous memory, and none of it may run.
/// musl's allocator maps pages that allow nothing when the program break
/// can't grow, and lets them be read and written with `mprotect`.
fn memory_rules() -> [Rule; 2] {
    use Rule::{Allow, AllowIfSet, UnlessSet};
    [
        UnlessSet(2, PROT_EXEC, Box::new(AllowIfSet(MMAP, 3, MAP_ANONYMOUS))),
        UnlessSet(2, PROT_EXEC, Box::new(Allow(MPROTECT))),
    ]
}

/// Every filter allows `restart_syscall`, which the kernel makes to go on
/// with a wait for a time, such as `poll` with a timeout, once a stop or a
/// freeze has interrupted it. It can only go on with a wait that this
/// thread began, and a wait reads or changes nothing. It comes last, so the
/// calls a filter makes most stay first.
fn compile(rules: &[Rule]) -> Vec<Instruction> {
    let kill = op(RETURN, 0, 0, RET_KILL_PROCESS);
    let mut program = vec![
        op(LOAD_WORD, 0, 0, OFFSET_ARCH),
        op(JUMP_EQUAL, 1, 0, AUDIT_ARCH_X86_64),
        kill,
        op(LOAD_WORD, 0, 0, OFFSET_NR),
        op(JUMP_AT_LEAST, 0, 1, X32_SYSCALLS),
        kill,
    ];
    for rule in rules.iter().chain([&Rule::Allow(RESTART_SYSCALL)]) {
        let (number, body) = compiled(rule);
        program.push(op(JUMP_EQUAL, 0, body.len() as u8, number));
        program.extend(body);
    }
    program.push(kill);
    program
}

/// The number of the call `rule` is for, and what the filter runs for it.
fn compiled(rule: &Rule) -> (u32, Vec<Instruction>) {
    let kill = op(RETURN, 0, 0, RET_KILL_PROCESS);
    let allow = op(RETURN, 0, 0, RET_ALLOW);
    let load = |index: u32| op(LOAD_WORD, 0, 0, OFFSET_ARGS + 8 * index);
    match rule {
        Rule::Allow(number) => (*number, vec![allow]),
        Rule::Refuse(number, errno) => (*number, vec![op(RETURN, 0, 0, RET_ERRNO | errno)]),
        Rule::AllowIf(number, index, values) => {
            let mut body = vec![load(*index)];
            for value in values {
                body.extend([op(JUMP_EQUAL, 0, 1, *value), allow]);
            }
            body.push(kill);
            (*number, body)
        }
        Rule::AllowIfSet(number, index, mask) => (
            *number,
            vec![load(*index), op(JUMP_SET, 0, 1, *mask), allow, kill],
        ),
        Rule::AllowUnless(number, index, value) => (
            *number,
            vec![load(*index), op(JUMP_EQUAL, 0, 1, *value), kill, allow],
        ),
        Rule::AllowUnlessEither(number, [first, second], value) => (
            *number,
            vec![
                load(*first),
                op(JUMP_EQUAL, 3, 0, *value),
                load(*second),
                op(JUMP_EQUAL, 1, 0, *value),
                allow,
                kill,
            ],
        ),
        Rule::AllowUnlessOrAllSet(number, (at, value), (index, mask)) => (
            *number,
            vec![
                load(*at),
                op(JUMP_EQUAL, 4, 0, *value),
                load(*index),
                op(AND, 0, 0, *mask),
                op(JUMP_EQUAL, 1, 0, *mask),
                allow,
                kill,
            ],
        ),
        Rule::AllowIfNull(number, index) => (
            *number,
            vec![
                load(*index),
                op(JUMP_EQUAL, 0, 3, 0),
                op(LOAD_WORD, 0, 0, OFFSET_ARGS + 8 * index + 4),
                op(JUMP_EQUAL, 0, 1, 0),
                allow,
                kill,
            ],
        ),
        Rule::UnlessSet(index, mask, rule) => {
            let (number, inside) = compiled(rule);
            let mut body = vec![load(*index), op(JUMP_SET, 0, 1, *mask), kill];
            body.extend(inside);
            (number, body)
        }
        Rule::When(index, value, rule) => {
            let (number, inside) = compiled(rule);
            let mut body = vec![load(*index), op(JUMP_EQUAL, 1, 0, *value), kill];
            body.extend(inside);
            (number, body)
        }
    }
}

/// Fails on a host that has no seccomp, or whose system call numbers the
/// filters don't have, which is every one but Linux x86_64.
fn supported() -> io::Result<()> {
    match cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        true => Ok(()),
        false => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "ap can't confine this process on this host yet, only on Linux x86_64",
        )),
    }
}

/// Confines every thread of this process, for the rest of its life. Call it
/// from the thread that will run the vCPU, once the VM is set up, because the
/// watchdog may signal only that thread, and no file can be opened after.
/// Only the descriptors in `readable` may be read.
#[cfg(target_os = "linux")]
pub fn confine(readable: &[RawFd]) -> io::Result<()> {
    // Before the call below, whose number is x86_64's.
    supported()?;
    let pid = std::process::id();
    // SAFETY: gettid takes no arguments and can't fail.
    let tid = unsafe { syscall(GETTID as c_long) } as u32;
    install(&rules(pid, tid, readable))
}

/// What a process that runs a guest, or its network, may do in macOS's
/// sandbox: nothing that the sandbox has a name for. That leaves it its
/// threads, its memory, the descriptors that it holds, and the VM that it
/// already made, whose vCPU runs, and whose interrupts arrive, as before.
#[cfg(target_os = "macos")]
const PROFILE: &std::ffi::CStr = c"(version 1)(deny default)";

/// What a network process that may connect out may do in macOS's sandbox:
/// what [`PROFILE`] allows, and connect and send to IPv4 and IPv6 addresses.
/// It can't bind an address, or listen. The sandbox has no rule that refuses
/// to make a Unix socket, under [`PROFILE`] either, but it refuses to bind
/// one, to connect one, and to send from one to an address, so the process
/// reaches nobody with it.
#[cfg(target_os = "macos")]
const CONNECTING_PROFILE: &std::ffi::CStr =
    c"(version 1)(deny default)(allow network-outbound (remote ip))";

/// Confines every thread of this process, for the rest of its life. Call it
/// once the VM is set up, because no file can be opened after. macOS's sandbox
/// doesn't check a read of a descriptor that is already open, so this can't
/// hold the process to `_readable`, as Linux does. A process that is in a
/// sandbox already can't enter another, so this fails there.
#[cfg(target_os = "macos")]
pub fn confine(_readable: &[RawFd]) -> io::Result<()> {
    enter_sandbox(PROFILE)
}

/// Puts this process in a sandbox with `profile`.
#[cfg(target_os = "macos")]
fn enter_sandbox(profile: &std::ffi::CStr) -> io::Result<()> {
    let mut error = std::ptr::null_mut();
    // SAFETY: the profile is a C string, and the call sets `error` to null or
    // to a C string, which is freed once, after its last use.
    unsafe {
        if sandbox_init(profile.as_ptr(), 0, &raw mut error) == 0 {
            return Ok(());
        }
        if error.is_null() {
            return Err(io::Error::last_os_error());
        }
        let said = std::ffi::CStr::from_ptr(error).to_string_lossy();
        let said = io::Error::other(format!(
            "macOS's sandbox said: {said}. If ap runs inside another sandbox, run it outside"
        ));
        sandbox_free_error(error);
        Err(said)
    }
}

/// Confines the share server, which has one thread, for the rest of its
/// life, and lets it make the changes `changes` names. Call it once every
/// share's root is open. Requests come from `socket`, and answers go back
/// on it. It asks the processes at `times` to set times. It can't lock,
/// unlock, or close `kept`, so a lock that `kept` holds lasts until it
/// exits.
pub fn confine_share_server(
    socket: RawFd,
    changes: Changes,
    times: &[RawFd],
    kept: Option<RawFd>,
) -> io::Result<()> {
    install(&share_server_rules(socket, changes, times, kept))
}

/// The filter of the process that sets a copy-on-write share's times,
/// which has one thread. Requests come from `socket`, and answers go back
/// on it. Landlock holds the files it opens to the tree it holds. It is
/// compiled here, before the process starts, because the process allocates
/// nothing.
pub fn share_times_filter(socket: RawFd) -> Filter {
    Filter(compile(&share_times_rules(socket)))
}

/// A filter that is compiled, to install later.
pub struct Filter(Vec<Instruction>);

impl Filter {
    /// Confines this process, which has one thread, for the rest of its
    /// life. It allocates only to say which other thread refused the
    /// filter, so with one thread, never.
    pub fn install(&self) -> io::Result<()> {
        load(&self.0)
    }
}

/// Confines the network process, which has one thread, for the rest of its
/// life. Call it once its stack is set up. Frames come from `link`, and go
/// back on it.
#[cfg(target_os = "linux")]
pub fn confine_network(link: RawFd) -> io::Result<()> {
    install(&network_rules(link))
}

/// Confines the network process for the rest of its life. Call it once its
/// stack is set up. As in [`confine`], the sandbox leaves the process every
/// descriptor that it holds, and not `_link` alone, and this fails in a
/// process that is in a sandbox already.
#[cfg(target_os = "macos")]
pub fn confine_network(_link: RawFd) -> io::Result<()> {
    enter_sandbox(PROFILE)
}

/// Confines the network process as [`confine_network`] does, but lets it
/// make IPv4 and IPv6 sockets, and connect out on them.
#[cfg(target_os = "linux")]
pub fn confine_network_connecting(link: RawFd) -> io::Result<()> {
    install(&network_connecting_rules(link))
}

/// Confines the network process as [`confine_network`] does, but lets it
/// make IPv4 and IPv6 sockets, and connect out on them.
#[cfg(target_os = "macos")]
pub fn confine_network_connecting(_link: RawFd) -> io::Result<()> {
    enter_sandbox(CONNECTING_PROFILE)
}

fn install(rules: &[Rule]) -> io::Result<()> {
    load(&compile(rules))
}

/// macOS has no seccomp, so nothing can install a filter there.
#[cfg(target_os = "macos")]
fn load(_instructions: &[Instruction]) -> io::Result<()> {
    supported()
}

/// Installs `instructions` on every thread, and caps `RLIMIT_CORE` at one
/// byte so a kill from the filter leaves no core dump on disk. A one-byte
/// limit stops both file dumps and pipe handlers like `systemd-coredump`,
/// while keeping `/proc/<pid>/*` readable to the same user.
#[cfg(target_os = "linux")]
fn load(instructions: &[Instruction]) -> io::Result<()> {
    supported()?;
    let mut limit = Rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    let program = Program {
        len: instructions.len() as u16,
        instructions: instructions.as_ptr(),
    };
    // SAFETY: each call matches the kernel's signature for these options.
    // `limit`, `program`, and the instructions it points to outlive the
    // calls that read or write them.
    unsafe {
        if getrlimit(RLIMIT_CORE, &raw mut limit) != 0 {
            return Err(io::Error::last_os_error());
        }
        let cap = 1.min(limit.rlim_max);
        limit = Rlimit {
            rlim_cur: cap,
            rlim_max: cap,
        };
        if setrlimit(RLIMIT_CORE, &raw const limit) != 0 {
            return Err(io::Error::last_os_error());
        }
        if prctl(
            PR_SET_NO_NEW_PRIVS,
            1 as c_ulong,
            0 as c_ulong,
            0 as c_ulong,
            0 as c_ulong,
        ) != 0
        {
            return Err(io::Error::last_os_error());
        }
        match syscall(
            SYS_SECCOMP,
            SECCOMP_SET_MODE_FILTER,
            SECCOMP_FILTER_FLAG_TSYNC,
            &raw const program,
        ) {
            0 => Ok(()),
            -1 => Err(io::Error::last_os_error()),
            thread => Err(io::Error::other(format!(
                "thread {thread} couldn't take the filter"
            ))),
        }
    }
}

/// Set to the panic that the process [`check_panic`] starts makes.
const PANIC_VARIABLE: &str = "VMM_CONFINED_PANIC";
/// The status a Rust program exits with once its panic unwinds.
const PANICKED: i32 = 101;

/// Starts this program again to panic with `panic`, and checks that it
/// exits as a Rust program does once its panic unwinds, and says `panic`.
/// It asks Rust for a backtrace if `backtrace` is set, and for none
/// otherwise. A function the test puts in `.init_array`, or in
/// `__mod_init_func` on macOS, asks
/// [`panics_with`] in that process, and if so, confines it, or starts the
/// process that confines itself, and panics with [`panic_status`], before
/// the test harness starts a thread the filter wasn't made for.
#[doc(hidden)]
pub fn check_panic(panic: &str, backtrace: bool) {
    let mut command = std::process::Command::new(std::env::current_exe().unwrap());
    command.env(PANIC_VARIABLE, panic);
    match backtrace {
        true => command.env("RUST_BACKTRACE", "1"),
        false => command
            .env_remove("RUST_BACKTRACE")
            .env_remove("RUST_LIB_BACKTRACE"),
    };
    let output = command.stdin(std::process::Stdio::null()).output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.code() == Some(PANICKED) && stderr.contains(panic),
        "{:?}\n{stderr}",
        output.status
    );
}

/// Whether [`check_panic`] started this process to panic with `panic`.
#[doc(hidden)]
pub fn panics_with(panic: &str) -> bool {
    std::env::var_os(PANIC_VARIABLE).is_some_and(|value| value == panic)
}

/// Panics with `panic`, and returns the status a Rust program exits with
/// once its panic unwinds, or 0 if it didn't unwind.
#[doc(hidden)]
pub fn panic_status(panic: &str) -> i32 {
    match std::panic::catch_unwind(|| panic!("{panic}")) {
        Ok(()) => 0,
        Err(_) => PANICKED,
    }
}

/// The status a process exited with, or 128 and the signal that killed it,
/// as a shell says.
#[doc(hidden)]
pub fn shell_status(status: std::process::ExitStatus) -> i32 {
    use std::os::unix::process::ExitStatusExt;
    (status.code()).unwrap_or_else(|| 128 + status.signal().unwrap())
}

/// Runs `body` as the whole of a process that a test started by running
/// its own program again, and ends the process with the status `body`
/// returns. A function the test puts in `.init_array` calls this, so the
/// process ends before the test harness starts a thread.
#[doc(hidden)]
pub fn own_process(body: impl FnOnce() -> i32) -> ! {
    // As the Rust runtime does before `main`, which hasn't run.
    // SAFETY: ignoring a signal changes no memory.
    unsafe { signal(SIGPIPE, SIG_IGN) };
    let status = body();
    // SAFETY: `_exit` ends the process at once.
    unsafe { _exit(status) }
}

/// Whether this process's program runs under the name `program`, as `ap`
/// names each process it starts. It reads `/proc`, because Rust may not
/// have read the arguments yet in a function in `.init_array`.
#[cfg(target_os = "linux")]
#[doc(hidden)]
pub fn started_as(program: &str) -> bool {
    let cmdline = std::fs::read("/proc/self/cmdline").unwrap();
    cmdline.starts_with(format!("{program}\0").as_bytes())
}

/// Whether this process's program runs under the name `program`, as `ap`
/// names each process it starts. On macOS, Rust asks the system for the
/// arguments, which has them from the start.
#[cfg(target_os = "macos")]
#[doc(hidden)]
pub fn started_as(program: &str) -> bool {
    std::env::args_os()
        .next()
        .is_some_and(|name| name == program)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PID: u32 = 4000;
    const TID: u32 = 4001;
    const TIOCSTI: u32 = 0x5412;
    const OPENAT2: u32 = 437;
    const FORK: u32 = 57;
    const VFORK: u32 = 58;
    const EXECVE: u32 = 59;
    const EXECVEAT: u32 = 322;
    const F_SETOWN: u32 = 8;
    const MAP_SHARED: u32 = 1;
    const MAP_PRIVATE: u32 = 2;
    const MAP_STACK: u32 = 0x2_0000;
    const CLONE_VFORK_VM: u32 = 0x4100;
    const LOAD_ARGUMENT_LIMIT: u32 = OFFSET_ARGS + 8 * 6;

    /// Runs the program the way the kernel does, on `struct seccomp_data`
    /// with the low halves of the arguments.
    fn run(arch: u32, number: u32, args: [u32; 6]) -> u32 {
        run_reading(&[], arch, number, args)
    }

    fn run_reading(readable: &[RawFd], arch: u32, number: u32, args: [u32; 6]) -> u32 {
        run_rules(&rules(PID, TID, readable), arch, number, args)
    }

    fn run_rules(rules: &[Rule], arch: u32, number: u32, args: [u32; 6]) -> u32 {
        run_wide(rules, arch, number, args.map(u64::from))
    }

    /// Runs the program on whole arguments, whose halves it loads apart.
    fn run_wide(rules: &[Rule], arch: u32, number: u32, args: [u64; 6]) -> u32 {
        let program = compile(rules);
        let mut accumulator = 0;
        let mut pc = 0;
        loop {
            let instruction = program[pc];
            pc += 1;
            let jump = |taken: bool| {
                usize::from(if taken {
                    instruction.if_true
                } else {
                    instruction.if_false
                })
            };
            match instruction.code {
                LOAD_WORD => {
                    accumulator = match instruction.value {
                        OFFSET_NR => number,
                        OFFSET_ARCH => arch,
                        offset if (OFFSET_ARGS..LOAD_ARGUMENT_LIMIT).contains(&offset) => {
                            let index = offset - OFFSET_ARGS;
                            let arg = args[(index / 8) as usize];
                            match index % 8 {
                                0 => arg as u32,
                                4 => (arg >> 32) as u32,
                                _ => panic!("a load inside an argument's half"),
                            }
                        }
                        offset => panic!("a load at {offset}"),
                    }
                }
                JUMP_EQUAL => pc += jump(accumulator == instruction.value),
                JUMP_AT_LEAST => pc += jump(accumulator >= instruction.value),
                JUMP_SET => pc += jump(accumulator & instruction.value != 0),
                AND => accumulator &= instruction.value,
                RETURN => return instruction.value,
                code => panic!("an unknown instruction {code:#x}"),
            }
        }
    }

    fn call(number: u32, args: [u32; 6]) -> u32 {
        run(AUDIT_ARCH_X86_64, number, args)
    }

    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    #[test]
    fn every_filter_says_that_the_host_is_not_supported() {
        for confined in [
            // A Mac has these three, and each would confine every other test.
            #[cfg(target_os = "linux")]
            confine(&[]),
            #[cfg(target_os = "linux")]
            confine_network(0),
            #[cfg(target_os = "linux")]
            confine_network_connecting(0),
            confine_share_server(0, Changes::Nothing, &[], None),
            share_times_filter(0).install(),
        ] {
            let error = confined.unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::Unsupported);
            assert!(error.to_string().contains("this host"), "{error}");
        }
    }

    #[test]
    fn what_a_running_vmm_needs_is_allowed() {
        for number in [WRITE, FUTEX, MUNMAP, RT_SIGRETURN, EXIT_GROUP] {
            assert_eq!(call(number, [0; 6]), RET_ALLOW, "{number}");
        }
        for request in [KVM_RUN, KVM_IRQ_LINE] {
            assert_eq!(call(IOCTL, [5, request as u32, 0, 0, 0, 0]), RET_ALLOW);
        }
        assert_eq!(call(CLONE, [0x003d_0f00, 0, 0, 0, 0, 0]), RET_ALLOW);
        assert_eq!(call(TGKILL, [PID, TID, 42, 0, 0, 0]), RET_ALLOW);
        assert_eq!(call(TKILL, [TID, 42, 0, 0, 0, 0]), RET_ALLOW);
        assert_eq!(call(FCNTL, [3, F_GETFD, 0, 0, 0, 0]), RET_ALLOW);
        let anonymous = MAP_PRIVATE | MAP_ANONYMOUS | MAP_STACK;
        assert_eq!(call(MMAP, [0, 4096, 3, anonymous, u32::MAX, 0]), RET_ALLOW);
    }

    #[test]
    fn starting_a_process_or_a_program_kills() {
        for number in [FORK, VFORK, EXECVE, EXECVEAT] {
            assert_eq!(call(number, [0; 6]), RET_KILL_PROCESS, "{number}");
        }
        assert_eq!(
            call(CLONE, [CLONE_VFORK_VM, 0, 0, 0, 0, 0]),
            RET_KILL_PROCESS
        );
        assert_eq!(call(CLONE3, [0; 6]), RET_ERRNO | ENOSYS);
    }

    #[test]
    fn opening_a_file_kills() {
        assert_eq!(call(OPENAT, [0; 6]), RET_KILL_PROCESS);
        assert_eq!(call(2, [0; 6]), RET_KILL_PROCESS);
    }

    #[test]
    fn mapping_a_file_that_is_already_open_kills() {
        for flags in [MAP_PRIVATE, MAP_SHARED] {
            assert_eq!(call(MMAP, [0, 4096, 1, flags, 0, 0]), RET_KILL_PROCESS);
        }
    }

    #[test]
    fn calls_that_reach_past_this_process_are_narrowed() {
        assert_eq!(call(IOCTL, [0, TIOCSTI, 0, 0, 0, 0]), RET_KILL_PROCESS);
        assert_eq!(call(TGKILL, [1, 1, 9, 0, 0, 0]), RET_KILL_PROCESS);
        assert_eq!(call(TKILL, [1, 9, 0, 0, 0, 0]), RET_KILL_PROCESS);
        assert_eq!(call(FCNTL, [3, F_SETOWN, 1, 0, 0, 0]), RET_KILL_PROCESS);
    }

    #[test]
    fn only_the_named_descriptor_can_be_read() {
        assert_eq!(call(READ, [0, 0, 0, 0, 0, 0]), RET_KILL_PROCESS);
        let reading = |fd| run_reading(&[7, 9], AUDIT_ARCH_X86_64, READ, [fd, 0, 0, 0, 0, 0]);
        assert_eq!(reading(7), RET_ALLOW);
        assert_eq!(reading(9), RET_ALLOW);
        assert_eq!(reading(0), RET_KILL_PROCESS);
        assert_eq!(reading(8), RET_KILL_PROCESS);
    }

    #[test]
    fn only_the_named_descriptor_can_be_read_at_an_offset() {
        assert_eq!(call(PREAD64, [0, 0, 0, 0, 0, 0]), RET_KILL_PROCESS);
        let reading = |fd| run_reading(&[7, 9], AUDIT_ARCH_X86_64, PREAD64, [fd, 0, 0, 0, 0, 0]);
        assert_eq!(reading(7), RET_ALLOW);
        assert_eq!(reading(9), RET_ALLOW);
        assert_eq!(reading(8), RET_KILL_PROCESS);
    }

    const SOCKET: u32 = 5;
    /// The socket to a process that sets times.
    const TIMES: u32 = 6;
    /// The directory that process holds.
    const TREE: u32 = 7;

    fn share_call(number: u32, args: [u32; 6]) -> u32 {
        run_rules(
            &share_server_rules(SOCKET as RawFd, Changes::Nothing, &[], None),
            AUDIT_ARCH_X86_64,
            number,
            args,
        )
    }

    fn writing_call(number: u32, args: [u64; 6]) -> u32 {
        let rules = share_server_rules(SOCKET as RawFd, Changes::FilesModesAndTimes, &[], None);
        run_wide(&rules, AUDIT_ARCH_X86_64, number, args)
    }

    fn copying_call(number: u32, args: [u32; 6]) -> u32 {
        let rules = share_server_rules(SOCKET as RawFd, Changes::Files, &[TIMES as RawFd], None);
        run_rules(&rules, AUDIT_ARCH_X86_64, number, args)
    }

    fn times_call(number: u32, args: [u64; 6]) -> u32 {
        let rules = share_times_rules(SOCKET as RawFd);
        run_wide(&rules, AUDIT_ARCH_X86_64, number, args)
    }

    const WRITING: [u32; 14] = [
        PWRITE64, FTRUNCATE, FALLOCATE, FSYNC, FDATASYNC, FCHMOD, UTIMENSAT, MKDIRAT, UNLINKAT,
        SYMLINKAT, LINKAT, RENAMEAT2, CAPGET, CAPSET,
    ];

    #[test]
    fn the_share_server_takes_locks_on_what_it_holds() {
        for command in [F_OFD_GETLK, F_OFD_SETLK] {
            assert_eq!(share_call(FCNTL, [4, command, 0, 0, 0, 0]), RET_ALLOW);
        }
        assert_eq!(share_call(FLOCK, [4, 0, 0, 0, 0, 0]), RET_ALLOW);
        // A lock that waits would hold the guest.
        let f_ofd_setlkw = 38;
        assert_eq!(
            share_call(FCNTL, [4, f_ofd_setlkw, 0, 0, 0, 0]),
            RET_KILL_PROCESS
        );
    }

    #[test]
    fn the_share_server_can_t_lock_unlock_or_close_what_it_keeps() {
        let kept = 9;
        let rules = share_server_rules(SOCKET as RawFd, Changes::Files, &[], Some(kept));
        for number in [FLOCK, CLOSE] {
            let call = |fd| run_rules(&rules, AUDIT_ARCH_X86_64, number, [fd, 0, 0, 0, 0, 0]);
            assert_eq!(call(kept as u32), RET_KILL_PROCESS, "{number}");
            assert_eq!(call(4), RET_ALLOW, "{number}");
        }
    }

    #[test]
    fn a_server_of_ro_shares_alone_changes_nothing() {
        for number in WRITING {
            assert_eq!(
                share_call(number, [4, 1, 4, 1, 0, 0]),
                RET_KILL_PROCESS,
                "{number}"
            );
            assert_eq!(
                writing_call(number, [4, 0, 4, 0, 0, 0]),
                RET_ALLOW,
                "{number}"
            );
        }
    }

    #[test]
    fn a_server_that_changes_files_does_so_beneath_what_it_holds() {
        let cwd = u64::from(AT_FDCWD);
        for (number, at) in [
            (MKDIRAT, 0),
            (UNLINKAT, 0),
            (SYMLINKAT, 1),
            (LINKAT, 0),
            (LINKAT, 2),
            (RENAMEAT2, 0),
            (RENAMEAT2, 2),
        ] {
            let mut args = [4, 1, 4, 1, 0, 0];
            args[at] = cwd;
            assert_eq!(
                writing_call(number, args),
                RET_KILL_PROCESS,
                "{number} {at}"
            );
        }
        // Times change only for a descriptor, never for a path, whichever
        // half of the pointer is set.
        for path in [1, 1 << 32, u64::MAX] {
            assert_eq!(
                writing_call(UTIMENSAT, [4, path, 0, 0, 0, 0]),
                RET_KILL_PROCESS
            );
        }
        assert_eq!(writing_call(UTIMENSAT, [4, 0, 1, 0, 0, 0]), RET_ALLOW);
        assert_eq!(writing_call(WRITE, [4, 0, 0, 0, 0, 0]), RET_KILL_PROCESS);
        for args in [[cwd, 0, 1, 0, 0, 0], [4, 0, 3, 0, 0, 0]] {
            assert_eq!(writing_call(OPENAT, args), RET_KILL_PROCESS);
        }
    }

    #[test]
    fn a_copy_on_write_server_changes_files_but_no_mode_time_or_link() {
        for number in WRITING {
            let expected = match number {
                FCHMOD | UTIMENSAT | SYMLINKAT | LINKAT | CAPGET | CAPSET => RET_KILL_PROCESS,
                _ => RET_ALLOW,
            };
            assert_eq!(
                copying_call(number, [4, 0, 4, 0, 0, 0]),
                expected,
                "{number}"
            );
        }
    }

    #[test]
    fn a_copy_on_write_server_asks_for_times_on_their_sockets_alone() {
        assert_eq!(copying_call(SENDMSG, [TIMES, 0, 0, 0, 0, 0]), RET_ALLOW);
        assert_eq!(copying_call(READ, [TIMES, 0, 0, 0, 0, 0]), RET_ALLOW);
        assert_eq!(copying_call(READ, [SOCKET, 0, 0, 0, 0, 0]), RET_ALLOW);
        for fd in [SOCKET, STDERR, 4] {
            assert_eq!(copying_call(SENDMSG, [fd, 0, 0, 0, 0, 0]), RET_KILL_PROCESS);
        }
        assert_eq!(
            share_call(SENDMSG, [TIMES, 0, 0, 0, 0, 0]),
            RET_KILL_PROCESS
        );
        assert_eq!(share_call(READ, [TIMES, 0, 0, 0, 0, 0]), RET_KILL_PROCESS);
    }

    #[test]
    fn the_times_process_sets_times_through_a_descriptor_alone() {
        let socket = u64::from(SOCKET);
        assert_eq!(times_call(RECVMSG, [socket, 0, 0, 0, 0, 0]), RET_ALLOW);
        assert_eq!(times_call(WRITE, [socket, 0, 0, 0, 0, 0]), RET_ALLOW);
        // From the tree, or a directory on the way beneath it, to read or
        // with `O_PATH`.
        let o_path = 0o1000_0000 | 0o200_0000;
        for (from, flags) in [(u64::from(TREE), 0), (4, o_path), (4, 0)] {
            let args = [from, 0, flags, 0, 0, 0];
            assert_eq!(times_call(OPENAT, args), RET_ALLOW, "{from} {flags:#o}");
        }
        assert_eq!(times_call(UTIMENSAT, [4, 0, 1, 0, 0, 0]), RET_ALLOW);
        for number in [FSTAT, CLOSE] {
            assert_eq!(times_call(number, [4, 0, 0, 0, 0, 0]), RET_ALLOW);
        }
        assert_eq!(
            times_call(FCNTL, [4, u64::from(F_GETFD), 0, 0, 0, 0]),
            RET_ALLOW
        );
        for path in [1, 1 << 32] {
            assert_eq!(
                times_call(UTIMENSAT, [4, path, 1, 0, 0, 0]),
                RET_KILL_PROCESS
            );
        }
        // Not from the working directory, and never with access mode 3 or
        // `O_TRUNC`, which Landlock may not check, or with `openat2`, whose
        // flags the filter can't read.
        let cwd = u64::from(AT_FDCWD);
        for args in [
            [cwd, 0, 0, 0, 0, 0],
            [4, 0, 3, 0, 0, 0],
            [4, 0, 0o1000_0003, 0, 0, 0],
            [4, 0, u64::from(O_TRUNC), 0, 0, 0],
        ] {
            assert_eq!(times_call(OPENAT, args), RET_KILL_PROCESS, "{args:?}");
        }
        assert_eq!(
            times_call(OPENAT2, [u64::from(TREE), 0, 0, 0, 0, 0]),
            RET_KILL_PROCESS
        );
        for fd in [4, u64::from(STDERR)] {
            assert_eq!(times_call(RECVMSG, [fd, 0, 0, 0, 0, 0]), RET_KILL_PROCESS);
            assert_eq!(times_call(WRITE, [fd, 0, 0, 0, 0, 0]), RET_KILL_PROCESS);
        }
        for number in WRITING
            .into_iter()
            .filter(|number| *number != UTIMENSAT)
            .chain([
                READ, PREAD64, SENDMSG, MMAP, BRK, OPENAT2, FORK, CLONE, EXECVE,
            ])
        {
            assert_eq!(
                times_call(number, [4, 0, 4, 0, 0, 0]),
                RET_KILL_PROCESS,
                "{number}"
            );
        }
    }

    #[test]
    fn the_share_server_reads_files_beneath_what_it_holds() {
        for number in [PREAD64, GETDENTS64, LSEEK, FSTAT, FSTATFS, CLOSE] {
            assert_eq!(
                share_call(number, [4, 0, 0, 0, 0, 0]),
                RET_ALLOW,
                "{number}"
            );
        }
        assert_eq!(share_call(FCNTL, [4, F_GETFD, 0, 0, 0, 0]), RET_ALLOW);
        // Reading, writing, or `O_PATH`, which Landlock holds to the roots
        // or which changes nothing, with any other flag but `O_TRUNC`.
        let o_path = 0o1000_0000;
        for flags in [0, 1, 2, o_path, o_path | 1, 0o2_0000_0000 | 0o404_0000 | 2] {
            let args = [4, 0, flags, 0, 0, 0];
            assert_eq!(share_call(OPENAT, args), RET_ALLOW, "{flags:#o}");
        }
        assert_eq!(share_call(READLINKAT, [4, 0, 0, 0, 0, 0]), RET_ALLOW);
        assert_eq!(share_call(NEWFSTATAT, [4, 0, 0, 0, 0, 0]), RET_ALLOW);
        assert_eq!(share_call(READ, [SOCKET, 0, 0, 0, 0, 0]), RET_ALLOW);
        assert_eq!(share_call(WRITE, [SOCKET, 0, 0, 0, 0, 0]), RET_ALLOW);
        assert_eq!(share_call(WRITE, [STDERR, 0, 0, 0, 0, 0]), RET_ALLOW);
    }

    // #3413: before Linux 6.2, Landlock lets an open for reading alone empty
    // the file.
    #[test]
    fn no_share_server_empties_a_file_as_it_opens_it() {
        for changes in [
            Changes::Nothing,
            Changes::Files,
            Changes::FilesModesAndTimes,
        ] {
            let rules = share_server_rules(SOCKET as RawFd, changes, &[], None);
            for access in [0, 1, 2] {
                let open = |flags| {
                    let args = [4, 0, access | flags, 0, 0, 0];
                    run_rules(&rules, AUDIT_ARCH_X86_64, OPENAT, args)
                };
                assert_eq!(open(O_TRUNC), RET_KILL_PROCESS, "{changes:?} {access}");
                assert_eq!(open(0), RET_ALLOW, "{changes:?} {access}");
            }
        }
    }

    #[test]
    fn the_share_server_can_t_open_by_path_start_anything_or_write_a_file() {
        for number in [OPENAT2, 2, FORK, VFORK, EXECVE, EXECVEAT, CLONE, CLONE3] {
            assert_eq!(
                share_call(number, [4, 0, 0, 0, 0, 0]),
                RET_KILL_PROCESS,
                "{number}"
            );
        }
        assert_eq!(
            share_call(OPENAT, [AT_FDCWD, 0, 0, 0, 0, 0]),
            RET_KILL_PROCESS
        );
        // Access mode 3 asks for neither reading nor writing, so Landlock
        // would check nothing, whatever else the flags hold.
        for flags in [3, 0o1000_0003, 0o2_0000_0003, u32::MAX] {
            let args = [4, 0, flags, 0, 0, 0];
            assert_eq!(share_call(OPENAT, args), RET_KILL_PROCESS, "{flags:#o}");
        }
        for number in [READLINKAT, NEWFSTATAT] {
            assert_eq!(
                share_call(number, [AT_FDCWD, 0, 0, 0, 0, 0]),
                RET_KILL_PROCESS,
                "{number}"
            );
        }
        assert_eq!(share_call(READ, [4, 0, 0, 0, 0, 0]), RET_KILL_PROCESS);
        assert_eq!(share_call(WRITE, [4, 0, 0, 0, 0, 0]), RET_KILL_PROCESS);
        assert_eq!(
            share_call(MMAP, [0, 4096, 1, MAP_PRIVATE, 4, 0]),
            RET_KILL_PROCESS
        );
        assert_eq!(
            share_call(IOCTL, [0, TIOCSTI, 0, 0, 0, 0]),
            RET_KILL_PROCESS
        );
        assert_eq!(
            share_call(FCNTL, [4, F_SETOWN, 1, 0, 0, 0]),
            RET_KILL_PROCESS
        );
    }

    fn network_call(number: u32, args: [u32; 6]) -> u32 {
        run_rules(
            &network_rules(SOCKET as RawFd),
            AUDIT_ARCH_X86_64,
            number,
            args,
        )
    }

    #[test]
    fn the_network_process_passes_frames_on_its_link() {
        assert_eq!(network_call(READ, [SOCKET, 0, 0, 0, 0, 0]), RET_ALLOW);
        assert_eq!(network_call(WRITE, [SOCKET, 0, 0, 0, 0, 0]), RET_ALLOW);
        assert_eq!(network_call(WRITE, [STDERR, 0, 0, 0, 0, 0]), RET_ALLOW);
        assert_eq!(network_call(WRITE, [1, 0, 0, 0, 0, 0]), RET_ALLOW);
        for number in [CLOCK_GETTIME, CLOSE, FUTEX, MUNMAP, BRK, EXIT_GROUP] {
            assert_eq!(network_call(number, [0; 6]), RET_ALLOW, "{number}");
        }
        let anonymous = MAP_PRIVATE | MAP_ANONYMOUS;
        assert_eq!(
            network_call(MMAP, [0, 4096, 3, anonymous, u32::MAX, 0]),
            RET_ALLOW
        );
    }

    #[test]
    fn the_network_process_can_t_start_anything_open_a_file_or_make_a_socket() {
        const SOCKET_CALL: u32 = 41;
        const CONNECT: u32 = 42;
        const SENDTO: u32 = 44;
        const SENDMSG: u32 = 46;
        const SOCKETPAIR: u32 = 53;
        for number in [
            OPENAT,
            2,
            OPENAT2,
            FORK,
            VFORK,
            EXECVE,
            EXECVEAT,
            CLONE,
            CLONE3,
            SOCKET_CALL,
            CONNECT,
            SENDTO,
            SENDMSG,
            SOCKETPAIR,
            IOCTL,
            PREAD64,
        ] {
            assert_eq!(network_call(number, [0; 6]), RET_KILL_PROCESS, "{number}");
        }
        assert_eq!(network_call(READ, [4, 0, 0, 0, 0, 0]), RET_KILL_PROCESS);
        assert_eq!(network_call(WRITE, [4, 0, 0, 0, 0, 0]), RET_KILL_PROCESS);
        assert_eq!(
            network_call(MMAP, [0, 4096, 1, MAP_PRIVATE, 4, 0]),
            RET_KILL_PROCESS
        );
        assert_eq!(
            network_call(FCNTL, [4, F_SETOWN, 1, 0, 0, 0]),
            RET_KILL_PROCESS
        );
    }

    fn connecting_call(number: u32, args: [u32; 6]) -> u32 {
        run_rules(
            &network_connecting_rules(SOCKET as RawFd),
            AUDIT_ARCH_X86_64,
            number,
            args,
        )
    }

    #[test]
    fn the_network_process_waits_on_its_link() {
        assert_eq!(network_call(RECVFROM, [SOCKET, 0, 0, 0, 0, 0]), RET_ALLOW);
        assert_eq!(network_call(RECVFROM, [4, 0, 0, 0, 0, 0]), RET_KILL_PROCESS);
        assert_eq!(network_call(POLL, [0; 6]), RET_ALLOW);
        assert_eq!(network_call(PPOLL, [0; 6]), RET_ALLOW);
    }

    #[test]
    fn a_connecting_network_process_makes_only_internet_sockets() {
        for domain in [AF_INET, AF_INET6] {
            assert_eq!(
                connecting_call(super::SOCKET, [domain, 1, 0, 0, 0, 0]),
                RET_ALLOW
            );
        }
        const AF_UNIX: u32 = 1;
        const AF_NETLINK: u32 = 16;
        const AF_PACKET: u32 = 17;
        for domain in [AF_UNIX, AF_NETLINK, AF_PACKET] {
            assert_eq!(
                connecting_call(super::SOCKET, [domain, 1, 0, 0, 0, 0]),
                RET_KILL_PROCESS,
                "{domain}"
            );
        }
        for number in [CONNECT, SENDTO, RECVFROM, GETSOCKOPT, SHUTDOWN, POLL] {
            assert_eq!(connecting_call(number, [4, 0, 0, 0, 0, 0]), RET_ALLOW);
        }
    }

    #[test]
    fn a_connecting_network_process_sets_no_socket_option_but_tcp_nodelay() {
        const SOL_IP: u32 = 0;
        const SOL_SOCKET: u32 = 1;
        const TCP_REPAIR: u32 = 19;
        const TCP_ULP: u32 = 31;
        let set = |level, option| connecting_call(SETSOCKOPT, [4, level, option, 0, 4, 0]);
        assert_eq!(set(IPPROTO_TCP, TCP_NODELAY), RET_ALLOW);
        for (level, option) in [
            (SOL_IP, TCP_NODELAY),
            (SOL_SOCKET, TCP_NODELAY),
            (IPPROTO_TCP, TCP_REPAIR),
            (IPPROTO_TCP, TCP_ULP),
        ] {
            assert_eq!(set(level, option), RET_KILL_PROCESS, "{level} {option}");
        }
        assert_eq!(
            network_call(SETSOCKOPT, [4, IPPROTO_TCP, TCP_NODELAY, 0, 4, 0]),
            RET_KILL_PROCESS
        );
    }

    #[test]
    fn a_connecting_network_process_draws_on_the_random_source() {
        assert_eq!(connecting_call(GETRANDOM, [0, 32, 0, 0, 0, 0]), RET_ALLOW);
    }

    #[test]
    fn a_connecting_network_process_still_can_t_start_anything_or_open_a_file() {
        const SENDMSG: u32 = 46;
        const SOCKETPAIR: u32 = 53;
        const BIND: u32 = 49;
        const LISTEN: u32 = 50;
        for number in [
            OPENAT, 2, OPENAT2, FORK, VFORK, EXECVE, EXECVEAT, CLONE, CLONE3, SENDMSG, SOCKETPAIR,
            BIND, LISTEN, IOCTL, PREAD64,
        ] {
            assert_eq!(
                connecting_call(number, [0; 6]),
                RET_KILL_PROCESS,
                "{number}"
            );
        }
        assert_eq!(connecting_call(READ, [4, 0, 0, 0, 0, 0]), RET_KILL_PROCESS);
        assert_eq!(connecting_call(WRITE, [4, 0, 0, 0, 0, 0]), RET_KILL_PROCESS);
        assert_eq!(
            connecting_call(MMAP, [0, 4096, 1, MAP_PRIVATE, 4, 0]),
            RET_KILL_PROCESS
        );
    }

    /// musl's allocator maps pages that allow nothing when the program
    /// break can't grow, and opens them with `mprotect`. No filter that
    /// maps memory lets it run.
    #[test]
    fn every_process_that_maps_memory_opens_memory_that_never_runs() {
        const PROT_READ_WRITE: u32 = 3;
        let socket = SOCKET as RawFd;
        let filters = [
            rules(PID, TID, &[]),
            share_server_rules(socket, Changes::Nothing, &[], None),
            share_server_rules(socket, Changes::Files, &[TIMES as RawFd], None),
            share_server_rules(socket, Changes::FilesModesAndTimes, &[], None),
            network_rules(socket),
            network_connecting_rules(socket),
        ];
        let anonymous = MAP_PRIVATE | MAP_ANONYMOUS;
        for rules in &filters {
            let call = |number, args| run_rules(rules, AUDIT_ARCH_X86_64, number, args);
            assert_eq!(
                call(MPROTECT, [0, 4096, PROT_READ_WRITE, 0, 0, 0]),
                RET_ALLOW
            );
            assert_eq!(call(MMAP, [0, 8192, 0, anonymous, u32::MAX, 0]), RET_ALLOW);
            for prot in [PROT_EXEC, PROT_READ_WRITE | PROT_EXEC] {
                assert_eq!(call(MPROTECT, [0, 4096, prot, 0, 0, 0]), RET_KILL_PROCESS);
                assert_eq!(
                    call(MMAP, [0, 4096, prot, anonymous, u32::MAX, 0]),
                    RET_KILL_PROCESS
                );
            }
        }
    }

    /// What the confined process's panic says.
    const PANIC: &str = "a confined network process panicked";

    /// The process that [`a_confined_network_process_reports_its_panic`]
    /// starts. It runs before the test harness, so that it is the process's
    /// only thread, as the network process is in `ap`.
    #[used]
    #[cfg_attr(target_os = "linux", unsafe(link_section = ".init_array"))]
    #[cfg_attr(target_os = "macos", unsafe(link_section = "__DATA,__mod_init_func"))]
    static PANICKING_PROCESS: extern "C" fn() = panicking_process;

    extern "C" fn panicking_process() {
        if !panics_with(PANIC) {
            return;
        }
        own_process(|| {
            #[cfg(target_os = "linux")]
            {
                let threads = std::fs::read_dir("/proc/self/task").unwrap().count();
                assert_eq!(threads, 1, "the network process has threads it doesn't own");
            }
            confine_network(0).unwrap();
            panic_status(PANIC)
        });
    }

    /// A panic says which thread panicked, which takes the thread's id. The
    /// network process panics when it can't write to its standard error,
    /// which can be a terminal that closed. A backtrace reads this program's
    /// file, so the process asks for none.
    #[test]
    fn a_confined_network_process_reports_its_panic() {
        check_panic(PANIC, false);
    }

    /// A test's program runs under the name it was started with, and
    /// under no other, such as a name that only starts that one.
    #[test]
    fn a_process_is_started_as_its_first_argument() {
        let first = std::env::args().next().unwrap();
        assert!(started_as(&first));
        assert!(!started_as(&first[..first.len() - 1]));
    }

    /// A call that waits for a time, such as `poll` with a timeout, goes on
    /// through `restart_syscall` when a stop or a freeze interrupted it. The
    /// network process waits so, and so does a VMM thread that parks for a
    /// time. The run process, the share servers, and the network process
    /// are in the process group of `ap run`, which job control stops.
    #[test]
    fn every_filter_lets_a_wait_go_on_after_a_stop() {
        let socket = SOCKET as RawFd;
        let filters = [
            rules(PID, TID, &[]),
            share_server_rules(socket, Changes::Nothing, &[], None),
            share_server_rules(socket, Changes::Files, &[TIMES as RawFd], None),
            share_server_rules(socket, Changes::FilesModesAndTimes, &[], None),
            share_times_rules(socket),
            network_rules(socket),
            network_connecting_rules(socket),
        ];
        for (index, rules) in filters.iter().enumerate() {
            let restarted = run_rules(rules, AUDIT_ARCH_X86_64, RESTART_SYSCALL, [0; 6]);
            assert_eq!(restarted, RET_ALLOW, "filter {index}");
        }
    }

    /// Set in the process that
    /// [`a_confined_network_process_waits_on_after_a_stop`] starts, which
    /// confines itself.
    #[cfg(target_os = "linux")]
    const WAITING_VARIABLE: &str = "VMM_CONFINED_WAIT";

    #[cfg(target_os = "linux")]
    const POLLIN: i16 = 1;

    /// `struct pollfd`.
    #[cfg(target_os = "linux")]
    #[repr(C)]
    struct PollFd {
        fd: c_int,
        events: i16,
        revents: i16,
    }

    /// The process that [`a_confined_network_process_waits_on_after_a_stop`]
    /// starts. It waits on its link, standard input, as the network process
    /// does, once it has said on standard output that it is confined. It
    /// exits 0 if the link woke it, and 2 otherwise.
    #[cfg(target_os = "linux")]
    #[used]
    #[unsafe(link_section = ".init_array")]
    static WAITING_PROCESS: extern "C" fn() = waiting_process;

    #[cfg(target_os = "linux")]
    extern "C" fn waiting_process() {
        if std::env::var_os(WAITING_VARIABLE).is_none() {
            return;
        }
        own_process(|| {
            confine_network(0).unwrap();
            let mut link = PollFd {
                fd: 0,
                events: POLLIN,
                revents: 0,
            };
            // SAFETY: the byte and `link` outlive the calls, which take
            // plain integers besides.
            unsafe {
                assert_eq!(syscall(WRITE as c_long, STDOUT, c"w".as_ptr(), 1), 1);
                let polled = syscall(POLL as c_long, &raw mut link, 1, 60_000);
                if polled == 1 { 0 } else { 2 }
            }
        });
    }

    /// The state that `/proc/<pid>/stat` gives a process, or none once it
    /// has gone.
    #[cfg(target_os = "linux")]
    fn state(pid: u32) -> Option<char> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        stat.rsplit_once(") ")?.1.chars().next()
    }

    #[cfg(target_os = "linux")]
    fn wait_for_state(process: &mut std::process::Child, wanted: char) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while state(process.id()) != Some(wanted) {
            if let Some(status) = process.try_wait().unwrap() {
                panic!("the process exited before it was {wanted}: {status:?}");
            }
            assert!(std::time::Instant::now() < deadline, "never {wanted}");
            #[expect(
                clippy::disallowed_methods,
                reason = "polls for the condition it waits for"
            )]
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    /// A terminal that stops `ap run` stops its network process too, while
    /// it waits on its link, and continues it after. The process goes on
    /// waiting. Only Linux runs the process before the test harness.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_confined_network_process_waits_on_after_a_stop() {
        use std::io::{Read, Write};
        use std::process::Stdio;
        const SIGCONT: c_int = 18;
        const SIGSTOP: c_int = 19;
        unsafe extern "C" {
            fn kill(pid: c_int, signal: c_int) -> c_int;
        }
        let mut process = std::process::Command::new(std::env::current_exe().unwrap())
            .env(WAITING_VARIABLE, "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let pid = process.id() as c_int;
        let mut confined = [0];
        let mut said = process.stdout.take().unwrap();
        said.read_exact(&mut confined).unwrap();
        assert_eq!(&confined, b"w");
        // Once it is confined, the process sleeps nowhere but in its wait.
        wait_for_state(&mut process, 'S');
        // SAFETY: `kill` takes plain integers, and the process is this
        // test's child, which hasn't been waited for.
        assert_eq!(unsafe { kill(pid, SIGSTOP) }, 0);
        wait_for_state(&mut process, 'T');
        // SAFETY: as above.
        assert_eq!(unsafe { kill(pid, SIGCONT) }, 0);
        // A process the filter killed has closed its end already.
        let _ = process.stdin.take().unwrap().write_all(b"x");
        let status = process.wait().unwrap();
        assert_eq!(status.code(), Some(0), "{status:?}");
    }

    #[test]
    fn another_architecture_or_the_x32_table_kills() {
        assert_eq!(run(0x4000_0003, WRITE, [0; 6]), RET_KILL_PROCESS);
        assert_eq!(call(X32_SYSCALLS | WRITE, [0; 6]), RET_KILL_PROCESS);
    }

    #[cfg(target_os = "linux")]
    const CORE_LIMIT_VARIABLE: &str = "VMM_CONFINED_CORE_LIMIT";
    #[cfg(target_os = "linux")]
    const CORE_HARD_ZERO_VARIABLE: &str = "VMM_CONFINED_CORE_HARD_ZERO";

    /// The process that [`every_filter_caps_the_core_limit_without_hiding_proc`]
    /// starts. It runs before the test harness, so it has one thread and
    /// confines itself with the filter named in [`CORE_LIMIT_VARIABLE`], then
    /// reports on fd 0 and waits until the parent closes its end.
    #[cfg(target_os = "linux")]
    #[used]
    #[unsafe(link_section = ".init_array")]
    static CORE_LIMIT_PROCESS: extern "C" fn() = core_limit_process;

    #[cfg(target_os = "linux")]
    extern "C" fn core_limit_process() {
        let Some(kind) = std::env::var_os(CORE_LIMIT_VARIABLE) else {
            return;
        };
        let kind = kind.to_str().unwrap();
        own_process(|| {
            // Set soft to 0 before confining (and hard to 0 when testing the
            // inherited-zero clamp), so the test proves `load` sets the limit
            // even under `prlimit --core=1`.
            let mut limit = Rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            // SAFETY: `limit` is valid for `getrlimit` to write.
            assert_eq!(unsafe { getrlimit(RLIMIT_CORE, &raw mut limit) }, 0);
            limit.rlim_cur = 0;
            if std::env::var_os(CORE_HARD_ZERO_VARIABLE).is_some() {
                limit.rlim_max = 0;
            }
            // SAFETY: `limit` is valid for `setrlimit`, and neither raises
            // `rlim_max` nor puts `rlim_cur` above it.
            assert_eq!(unsafe { setrlimit(RLIMIT_CORE, &raw const limit) }, 0);

            let use_recvmsg = match kind {
                "vmm" => {
                    confine(&[0]).unwrap();
                    false
                }
                "share-server" => {
                    confine_share_server(0, Changes::Nothing, &[], None).unwrap();
                    false
                }
                "share-times" => {
                    let filter = share_times_filter(0);
                    let installed = filter.install();
                    // The times filter allows no heap release, so keep the
                    // compiled instructions until `_exit`.
                    std::mem::forget(filter);
                    installed.unwrap();
                    true
                }
                "network" => {
                    confine_network(0).unwrap();
                    false
                }
                "network-connecting" => {
                    confine_network_connecting(0).unwrap();
                    false
                }
                other => panic!("unknown filter {other}"),
            };

            let ready = b'c';
            // SAFETY: `ready` outlives the 1-byte write to fd 0.
            let written =
                unsafe { syscall(WRITE as c_long, 0 as c_long, &raw const ready, 1 as c_long) };
            assert_eq!(written, 1);
            let mut byte = 0u8;
            if use_recvmsg {
                #[repr(C)]
                struct IoVec {
                    base: *mut u8,
                    len: usize,
                }
                #[repr(C)]
                struct MsgHdr {
                    name: *mut std::ffi::c_void,
                    namelen: u32,
                    iov: *mut IoVec,
                    iovlen: usize,
                    control: *mut std::ffi::c_void,
                    controllen: usize,
                    flags: c_int,
                }
                let mut iov = IoVec {
                    base: &raw mut byte,
                    len: 1,
                };
                let mut msg = MsgHdr {
                    name: std::ptr::null_mut(),
                    namelen: 0,
                    iov: &raw mut iov,
                    iovlen: 1,
                    control: std::ptr::null_mut(),
                    controllen: 0,
                    flags: 0,
                };
                // SAFETY: `msg`, `iov`, and `byte` outlive `recvmsg` and match
                // Linux's `struct user_msghdr` / `struct iovec` layout.
                let received =
                    unsafe { syscall(RECVMSG as c_long, 0 as c_long, &raw mut msg, 0 as c_long) };
                if received >= 0 { 0 } else { 2 }
            } else {
                // SAFETY: `byte` outlives the 1-byte read from fd 0.
                let read =
                    unsafe { syscall(READ as c_long, 0 as c_long, &raw mut byte, 1 as c_long) };
                if read >= 0 { 0 } else { 2 }
            }
        });
    }

    #[cfg(target_os = "linux")]
    fn core_limits(pid: u32) -> (String, String) {
        let limits = std::fs::read_to_string(format!("/proc/{pid}/limits")).unwrap();
        let line = limits
            .lines()
            .find_map(|line| line.strip_prefix("Max core file size"))
            .unwrap();
        let mut fields = line.split_whitespace();
        let soft = fields.next().unwrap().to_owned();
        let hard = fields.next().unwrap().to_owned();
        (soft, hard)
    }

    /// Confines a child with each filter and checks that `/proc/<pid>/limits`
    /// caps `RLIMIT_CORE` at 1 byte (or 0 when the hard limit is 0) while
    /// `/proc/<pid>/*` stays readable to the same user.
    #[cfg(target_os = "linux")]
    #[test]
    fn every_filter_caps_the_core_limit_without_hiding_proc() {
        use std::io::Read;
        use std::os::fd::OwnedFd;
        use std::os::unix::net::UnixStream;
        use std::process::Stdio;
        use std::time::Duration;

        let mut own = Rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: `own` is valid for `getrlimit` to write.
        assert_eq!(unsafe { getrlimit(RLIMIT_CORE, &raw mut own) }, 0);
        let normal_expected = if own.rlim_max == 0 {
            ("0", "0")
        } else {
            ("1", "1")
        };

        let cases = [
            ("vmm", false, normal_expected),
            ("share-server", false, normal_expected),
            ("share-times", false, normal_expected),
            ("network", false, normal_expected),
            ("network-connecting", false, normal_expected),
            ("vmm", true, ("0", "0")),
        ];
        for (kind, hard_zero, expected) in cases {
            let (mut mine, theirs) = UnixStream::pair().unwrap();
            mine.set_read_timeout(Some(Duration::from_secs(30)))
                .unwrap();
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command
                .env(CORE_LIMIT_VARIABLE, kind)
                .stdin(Stdio::from(OwnedFd::from(theirs)))
                .stdout(Stdio::null());
            if hard_zero {
                command.env(CORE_HARD_ZERO_VARIABLE, "1");
            } else {
                command.env_remove(CORE_HARD_ZERO_VARIABLE);
            }
            let mut child = command.spawn().unwrap();
            let mut ready = [0];
            mine.read_exact(&mut ready)
                .unwrap_or_else(|e| panic!("{kind} (hard_zero={hard_zero}): {e}"));
            assert_eq!(&ready, b"c");

            let pid = child.id();
            let actual = core_limits(pid);
            let smaps = std::fs::read(format!("/proc/{pid}/smaps_rollup"));
            let environ = std::fs::read(format!("/proc/{pid}/environ"));
            let fds = std::fs::read_dir(format!("/proc/{pid}/fd"));

            drop(mine);
            let status = child.wait().unwrap();
            assert_eq!(
                status.code(),
                Some(0),
                "{kind} (hard_zero={hard_zero}): {status:?}"
            );
            assert_eq!(
                (actual.0.as_str(), actual.1.as_str()),
                expected,
                "{kind} (hard_zero={hard_zero})"
            );
            assert!(
                smaps.is_ok(),
                "{kind}: /proc/{pid}/smaps_rollup unreadable: {smaps:?}"
            );
            assert!(
                environ.is_ok(),
                "{kind}: /proc/{pid}/environ unreadable: {environ:?}"
            );
            assert!(fds.is_ok(), "{kind}: /proc/{pid}/fd unreadable: {fds:?}");
        }
    }
}
