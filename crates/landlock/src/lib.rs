//! Landlock, which lets a process open files only beneath the roots it
//! names. It holds the share server to the shares' roots even if its own
//! code were turned against it, and `confine` holds a test program to what
//! it declares it reads. A filter can't read the name an open takes, so
//! this is what keeps a file outside every root closed.
//!
//! It has no dependencies, so a workspace that `xtask`'s tests make can
//! copy it, and build `confine` without a registry. It declares the few
//! calls it makes, which the C library that `std` links has.
#![cfg(target_os = "linux")]

use std::ffi::{c_int, c_long};
use std::fs::File;
use std::io;
use std::mem::ManuallyDrop;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};

unsafe extern "C" {
    fn syscall(number: c_long, ...) -> c_long;
    fn prctl(option: c_int, ...) -> c_int;
}

// Landlock's calls have the same numbers on every architecture.
const CREATE_RULESET: c_long = 444;
const ADD_RULE: c_long = 445;
const RESTRICT_SELF: c_long = 446;
const NO_NEW_PRIVS: c_int = 38;

const CREATE_RULESET_VERSION: u32 = 1;
const RULE_PATH_BENEATH: u32 = 1;

const WRITE_FILE: u64 = 1 << 1;
const READ_FILE: u64 = 1 << 2;
const READ_DIR: u64 = 1 << 3;
const REMOVE_DIR: u64 = 1 << 4;
const REMOVE_FILE: u64 = 1 << 5;
const MAKE_DIR: u64 = 1 << 7;
const MAKE_REG: u64 = 1 << 8;
const MAKE_SOCK: u64 = 1 << 9;
const MAKE_FIFO: u64 = 1 << 10;
const MAKE_SYM: u64 = 1 << 12;
const REFER: u64 = 1 << 13;
/// Every right that [`LEAST`] knows, which is every right but the ones later
/// versions add.
const LEAST_RIGHTS: u64 = (1 << 14) - 1;
const TRUNCATE: u64 = 1 << 14;
const IOCTL_DEV: u64 = 1 << 15;
/// The rights a rule on a file, not a directory, may hold, as far as
/// [`allowed`] gives any.
const FILE_RIGHTS: u64 = READ_FILE | WRITE_FILE | TRUNCATE;

/// The oldest version that this crate restricts a process with, which Linux
/// 5.19 has. The one before it refuses every move or link of a file to another
/// directory, whatever the rules say.
pub const LEAST: c_long = 2;

/// `struct landlock_ruleset_attr`, as far as the first version reads it.
#[repr(C)]
struct Ruleset {
    handled_access_fs: u64,
}

/// `struct landlock_path_beneath_attr`, which the kernel packs.
#[repr(C, packed)]
struct PathBeneath {
    allowed_access: u64,
    parent_fd: i32,
}

/// What a process may do beneath a root, or to a root that is a file.
pub enum Access {
    Read,
    /// Reading, and changing files, directories, symlinks, FIFOs, and
    /// sockets. Never running a file, or making a device. Landlock checks a
    /// move or a link of a FIFO or a socket as it checks making one, so only
    /// a filter can keep a process that moves them from making them.
    ReadWrite,
}

/// Every file right that `version`, [`LEAST`] or newer, knows of.
fn handled(version: c_long) -> u64 {
    let mut rights = LEAST_RIGHTS;
    if version >= 3 {
        rights |= TRUNCATE;
    }
    if version >= 5 {
        rights |= IOCTL_DEV;
    }
    rights
}

fn allowed(access: &Access) -> u64 {
    match access {
        Access::Read => READ_FILE | READ_DIR,
        Access::ReadWrite => {
            READ_FILE
                | READ_DIR
                | WRITE_FILE
                | REMOVE_DIR
                | REMOVE_FILE
                | MAKE_DIR
                | MAKE_REG
                | MAKE_SOCK
                | MAKE_FIFO
                | MAKE_SYM
                | REFER
                | TRUNCATE
        }
    }
}

fn check(result: c_long) -> io::Result<c_long> {
    match result {
        -1 => Err(io::Error::last_os_error()),
        value => Ok(value),
    }
}

/// Lets this process open files only beneath `roots`, or a root that is a
/// file, each as its access says, for the rest of its life. Fails, and
/// changes nothing, on a kernel whose Landlock is older than [`LEAST`], or
/// that has none.
pub fn restrict(roots: &[(BorrowedFd, Access)]) -> io::Result<()> {
    let rules: Vec<(BorrowedFd, u64)> = (roots.iter())
        .map(|(root, access)| (*root, allowed(access)))
        .collect();
    match restrict_rights(u64::MAX, &rules)? {
        true => Ok(()),
        false => Err(io::ErrorKind::Unsupported.into()),
    }
}

/// Lets this process read what a file holds only beneath `roots`, or a root
/// that is a file, for the rest of its life. It may still list any
/// directory, and write, make, move, and remove anything its user may.
/// Returns false, and changes nothing, on a kernel whose Landlock is older
/// than [`LEAST`], or that has none.
pub fn restrict_reading(roots: &[BorrowedFd]) -> io::Result<bool> {
    // Landlock refuses to move or link a file to another directory unless a
    // rule allows it, even when the ruleset handles nothing else.
    let everything = File::open("/")?;
    let rules: Vec<(BorrowedFd, u64)> = (roots.iter().map(|root| (*root, READ_FILE)))
        .chain([(everything.as_fd(), REFER)])
        .collect();
    restrict_rights(READ_FILE | REFER, &rules)
}

/// The version of this kernel's Landlock, which is below 1 when it has none, or
/// has it turned off.
pub fn version() -> c_long {
    // SAFETY: asking for the version takes no pointer.
    unsafe {
        syscall(
            CREATE_RULESET,
            std::ptr::null::<Ruleset>(),
            0usize,
            CREATE_RULESET_VERSION,
        )
    }
}

/// Restricts the rights in `only` that this kernel knows of, but where a
/// rule allows them: each a root, and the rights it allows beneath it. Returns
/// false, and changes nothing, on a kernel whose Landlock is older than
/// [`LEAST`].
fn restrict_rights(only: u64, rules: &[(BorrowedFd, u64)]) -> io::Result<bool> {
    let version = version();
    if version < LEAST {
        return Ok(false);
    }
    let handled = handled(version) & only;
    let ruleset = Ruleset {
        handled_access_fs: handled,
    };
    // SAFETY: `ruleset` outlives the call, which returns a new descriptor.
    let fd = check(unsafe {
        syscall(
            CREATE_RULESET,
            &raw const ruleset,
            size_of::<Ruleset>(),
            0u32,
        )
    })?;
    // SAFETY: the descriptor is new, and nothing else owns it.
    let ruleset_fd = unsafe { OwnedFd::from_raw_fd(fd as i32) };
    for (root, rights) in rules {
        let mut rights = rights & handled;
        if !is_directory(*root)? {
            rights &= FILE_RIGHTS;
        }
        if rights == 0 {
            continue;
        }
        let rule = PathBeneath {
            allowed_access: rights,
            parent_fd: root.as_raw_fd(),
        };
        // SAFETY: `rule` outlives the call.
        check(unsafe {
            syscall(
                ADD_RULE,
                ruleset_fd.as_raw_fd(),
                RULE_PATH_BENEATH,
                &raw const rule,
                0u32,
            )
        })?;
    }
    // SAFETY: both calls match the kernel's signatures. Landlock needs
    // `no_new_privs`.
    unsafe {
        check(c_long::from(prctl(
            NO_NEW_PRIVS,
            1 as c_long,
            0 as c_long,
            0 as c_long,
            0 as c_long,
        )))?;
        check(syscall(RESTRICT_SELF, ruleset_fd.as_raw_fd(), 0u32))?;
    }
    Ok(true)
}

/// Whether `fd` is a directory, which `fstat` says even of a descriptor
/// opened with `O_PATH`.
fn is_directory(fd: BorrowedFd) -> io::Result<bool> {
    // SAFETY: the file only borrows the descriptor, and never closes it.
    let file = ManuallyDrop::new(unsafe { File::from_raw_fd(fd.as_raw_fd()) });
    Ok(file.metadata()?.is_dir())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, File, OpenOptions};
    use std::path::Path;
    use std::process::Command;

    const ROOT_VARIABLE: &str = "LANDLOCK_TEST_ROOT";
    const READING_VARIABLE: &str = "LANDLOCK_TEST_READING_ROOT";

    /// Restricts itself to a root, then tries files inside and outside it.
    /// It does nothing in a normal test run.
    #[test]
    fn restricted_process() {
        let Some(base) = std::env::var_os(ROOT_VARIABLE) else {
            return;
        };
        let base = Path::new(&base);
        let root = File::open(base.join("root")).unwrap();
        // A file of its own, beside the root, which only file rights reach.
        let file = File::open(base.join("file")).unwrap();
        restrict(&[
            (root.as_fd(), Access::Read),
            (file.as_fd(), Access::ReadWrite),
        ])
        .unwrap();
        let file_read = fs::read(base.join("file")).map(drop);
        let file_written = OpenOptions::new()
            .write(true)
            .open(base.join("file"))
            .map(drop);
        println!("file {file_read:?} {file_written:?}");
        let inside = fs::read(base.join("root/inside")).map(drop);
        let listed = fs::read_dir(base.join("root")).map(drop);
        let outside = fs::read(base.join("outside")).map(drop);
        let written = OpenOptions::new()
            .write(true)
            .open(base.join("root/inside"))
            .map(drop);
        println!("inside {inside:?} listed {listed:?} outside {outside:?} written {written:?}");
    }

    /// Restricts only its reading to a root, then reads and writes inside
    /// and outside it. It does nothing in a normal test run.
    #[test]
    fn reading_restricted_process() {
        let Some(base) = std::env::var_os(READING_VARIABLE) else {
            return;
        };
        let base = Path::new(&base);
        let root = File::open(base.join("root")).unwrap();
        fs::create_dir_all(base.join("root/below")).unwrap();
        if !restrict_reading(&[root.as_fd()]).unwrap() {
            println!("unrestricted");
            return;
        }
        let inside = fs::read(base.join("root/inside")).map(drop);
        let outside = fs::read(base.join("outside")).map(drop);
        let written = fs::write(base.join("outside"), "changed");
        let listed = fs::read_dir(base).map(drop);
        let moved = fs::rename(base.join("root/inside"), base.join("root/below/inside"));
        let made_readable = fs::rename(base.join("file"), base.join("root/file"));
        println!("inside {inside:?} outside {outside:?} written {written:?}");
        println!("listed {listed:?} moved {moved:?} made readable {made_readable:?}");
    }

    /// Runs the test `name` of this program, with `variable` set to a new
    /// directory that holds `root/inside`, `outside`, and `file`, and
    /// returns what it printed.
    fn restricted(name: &str, variable: &str) -> String {
        // Outside the tree, where `confine` lets the gate's run of this test
        // read anything.
        let base = std::env::temp_dir()
            .join("landlock-test")
            .join(format!("{}-{name}", std::process::id()));
        fs::create_dir_all(base.join("root")).unwrap();
        fs::write(base.join("root/inside"), "in").unwrap();
        fs::write(base.join("outside"), "out").unwrap();
        fs::write(base.join("file"), "file").unwrap();
        let output = Command::new(std::env::current_exe().unwrap())
            .args([name, "--exact", "--nocapture", "--test-threads=1"])
            .env(variable, &base)
            .output()
            .unwrap();
        let _ = fs::remove_dir_all(&base);
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    const DENIED: &str = "Err(Os { code: 13, kind: PermissionDenied";

    #[test]
    fn a_restricted_process_reads_only_beneath_its_roots() {
        let output = restricted("tests::restricted_process", ROOT_VARIABLE);
        assert!(
            output.contains(&format!("inside Ok(()) listed Ok(()) outside {DENIED}")),
            "{output}"
        );
        assert!(output.contains(&format!("written {DENIED}")), "{output}");
        assert!(output.contains("file Ok(()) Ok(())"), "{output}");
    }

    #[test]
    fn a_process_restricted_in_reading_reads_only_beneath_its_roots_and_changes_anything() {
        let output = restricted("tests::reading_restricted_process", READING_VARIABLE);
        if version() < LEAST {
            assert!(output.contains("unrestricted"), "{output}");
            return;
        }
        assert!(
            output.contains(&format!("inside Ok(()) outside {DENIED}")),
            "{output}"
        );
        assert!(output.contains("written Ok(())"), "{output}");
        assert!(output.contains("listed Ok(()) moved Ok(())"), "{output}");
        let cross_device = "made readable Err(Os { code: 18, kind: CrossesDevices";
        assert!(output.contains(cross_device), "{output}");
    }

    #[test]
    fn each_version_handles_the_rights_it_knows() {
        assert_eq!(handled(2), 0x3fff);
        assert_eq!(handled(4), 0x7fff);
        assert_eq!(handled(6), 0xffff);
    }

    #[test]
    fn a_read_only_root_allows_reading_alone() {
        assert_eq!(allowed(&Access::Read), 0b1100);
    }

    #[test]
    fn a_read_write_root_never_runs_a_file_or_makes_a_device() {
        let rights = allowed(&Access::ReadWrite);
        let execute = 1;
        let device = (1 << 6) | (1 << 11);
        assert_eq!(rights & (execute | device | IOCTL_DEV), 0);
        // What moving a FIFO or a socket takes.
        let moved = MAKE_FIFO | MAKE_SOCK | REFER;
        assert_eq!(rights & (moved | TRUNCATE), moved | TRUNCATE);
        assert_eq!(rights.count_ones(), 12);
    }
}
