//! A static program for T1: it runs in the guest as `agent`, exercises POSIX
//! shared memory (`shm_open` / `shm_unlink`) and named semaphores (`sem_open` /
//! `sem_close` / `sem_unlink`), inspects `/dev/shm`'s filesystem and mode, and
//! checks that `/dev/shm`, `/tmp`, and `/home/agent` share the 256 MiB limit.

#![cfg_attr(
    not(target_os = "linux"),
    expect(unused_imports, reason = "only the Linux guest runs this")
)]

use std::ffi::CStr;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::mem::MaybeUninit;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::ptr;

#[cfg(not(target_os = "linux"))]
fn main() {}

#[cfg(target_os = "linux")]
fn main() {
    const MIB: usize = 1 << 20;
    const IN_SHM: usize = 96;
    const IN_TMP: usize = 96;
    const IN_HOME: usize = 128;

    // SAFETY: `geteuid` takes no pointers and never fails.
    let euid = unsafe { libc::geteuid() };
    println!("euid={euid}");

    let fstype = shm_fstype();
    println!("shm_fstype={fstype}");

    let mode = fs::metadata("/dev/shm")
        .map(|metadata| format!("{:o}", metadata.permissions().mode() & 0o7777));
    println!(
        "shm_mode={}",
        mode.unwrap_or_else(|error| error.to_string())
    );

    let mounts = fs::read_to_string("/proc/mounts").unwrap_or_default();
    let line = mounts
        .lines()
        .find(|line| line.split(' ').nth(1) == Some("/dev/shm"))
        .unwrap_or_default();
    println!(
        "shm_mount_fstype={}",
        line.split(' ').nth(2).unwrap_or_default()
    );
    println!("shm_options={}", line.split(' ').nth(3).unwrap_or_default());

    println!(
        "shm={}",
        check_shm().unwrap_or_else(|error| error.to_string())
    );
    println!(
        "sem={}",
        check_sem().unwrap_or_else(|error| error.to_string())
    );

    let (shm_fill, shm_fill_error) = fill_shm(c"/ap-shm-fill", IN_SHM, MIB);
    let (tmp_fill, tmp_fill_error) = fill_file("/tmp/ap-shm-fill", IN_TMP, MIB);
    let (home_fill, home_fill_error) = fill_file("/home/agent/ap-shm-fill", IN_HOME, MIB);
    let (shm_after, shm_after_error) = fill_shm(c"/ap-shm-after", 1, MIB);
    let (tmp_after, tmp_after_error) = fill_file("/tmp/ap-shm-after", 1, MIB);

    // SAFETY: both names are static NUL-terminated strings.
    unsafe {
        libc::shm_unlink(c"/ap-shm-fill".as_ptr());
        libc::shm_unlink(c"/ap-shm-after".as_ptr());
    }
    let _ = fs::remove_file("/tmp/ap-shm-fill");
    let _ = fs::remove_file("/tmp/ap-shm-after");
    let _ = fs::remove_file("/home/agent/ap-shm-fill");

    println!("shm_fill={shm_fill}");
    println!("shm_fill_error={shm_fill_error}");
    println!("tmp_fill={tmp_fill}");
    println!("tmp_fill_error={tmp_fill_error}");
    println!("home_fill={home_fill}");
    println!("home_fill_error={home_fill_error}");
    println!("shm_after={shm_after}");
    println!("shm_after_error={shm_after_error}");
    println!("tmp_after={tmp_after}");
    println!("tmp_after_error={tmp_after_error}");
}

#[cfg(target_os = "linux")]
fn shm_fstype() -> String {
    let mut stat = MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: `/dev/shm` is a static NUL-terminated string, and `stat` is valid
    // for a `statfs` write.
    let result = unsafe { libc::statfs(c"/dev/shm".as_ptr(), stat.as_mut_ptr()) };
    if result != 0 {
        return io::Error::last_os_error().to_string();
    }
    // SAFETY: `statfs` succeeded and initialized `stat`.
    let stat = unsafe { stat.assume_init() };
    #[cfg(target_env = "musl")]
    let magic = libc::TMPFS_MAGIC as u64;
    #[cfg(not(target_env = "musl"))]
    let magic = libc::TMPFS_MAGIC;
    if stat.f_type == magic {
        "tmpfs".to_owned()
    } else {
        format!("{:#x}", stat.f_type)
    }
}

#[cfg(target_os = "linux")]
fn check_shm() -> Result<String, String> {
    const PAYLOAD: &[u8] = b"hello shared memory";
    let name = c"/ap-shm-probe";

    // SAFETY: `name` is a static NUL-terminated string.
    let fd = unsafe {
        libc::shm_open(
            name.as_ptr(),
            libc::O_CREAT | libc::O_EXCL | libc::O_RDWR,
            0o600,
        )
    };
    if fd < 0 {
        return Err(format!("create: {}", io::Error::last_os_error()));
    }
    // SAFETY: `shm_open` returned a fresh file descriptor owned here.
    let file = unsafe { File::from_raw_fd(fd) };

    if !Path::new("/dev/shm/ap-shm-probe").exists() {
        return Err("missing /dev/shm/ap-shm-probe".to_owned());
    }

    // SAFETY: `file` is an open writable descriptor.
    if unsafe { libc::ftruncate(file.as_raw_fd(), PAYLOAD.len() as libc::off_t) } != 0 {
        return Err(format!("ftruncate: {}", io::Error::last_os_error()));
    }
    // SAFETY: mapping `PAYLOAD.len()` bytes of `file` at an OS-chosen address.
    let mapped = unsafe {
        libc::mmap(
            ptr::null_mut(),
            PAYLOAD.len(),
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            file.as_raw_fd(),
            0,
        )
    };
    if mapped == libc::MAP_FAILED {
        return Err(format!("mmap: {}", io::Error::last_os_error()));
    }
    // SAFETY: `mapped` points to `PAYLOAD.len()` valid writable bytes.
    unsafe {
        ptr::copy_nonoverlapping(PAYLOAD.as_ptr(), mapped.cast::<u8>(), PAYLOAD.len());
        libc::munmap(mapped, PAYLOAD.len());
    }
    drop(file);

    // SAFETY: `name` is a static NUL-terminated string.
    let reopened = unsafe { libc::shm_open(name.as_ptr(), libc::O_RDONLY, 0) };
    if reopened < 0 {
        return Err(format!("reopen: {}", io::Error::last_os_error()));
    }
    // SAFETY: `shm_open` returned a fresh file descriptor owned here.
    let mut reader = unsafe { File::from_raw_fd(reopened) };
    let mut seen = Vec::new();
    reader
        .read_to_end(&mut seen)
        .map_err(|error| format!("read: {error}"))?;
    drop(reader);
    if seen != PAYLOAD {
        return Err(format!("payload mismatch: {seen:?}"));
    }

    // SAFETY: `name` is a static NUL-terminated string.
    if unsafe { libc::shm_unlink(name.as_ptr()) } != 0 {
        return Err(format!("unlink: {}", io::Error::last_os_error()));
    }

    // SAFETY: `name` is a static NUL-terminated string.
    let after = unsafe { libc::shm_open(name.as_ptr(), libc::O_RDONLY, 0) };
    if after >= 0 {
        // SAFETY: close unexpected descriptor.
        unsafe { libc::close(after) };
        return Err("reopen after unlink succeeded".to_owned());
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() != Some(libc::ENOENT) {
        return Err(format!("reopen after unlink: {error}"));
    }

    Ok("ok".to_owned())
}

#[cfg(target_os = "linux")]
fn check_sem() -> Result<String, String> {
    let name = c"/ap-sem-probe";

    // SAFETY: `name` is a static NUL-terminated string; `O_CREAT` takes mode
    // and initial value as `c_uint`.
    let first = unsafe {
        libc::sem_open(
            name.as_ptr(),
            libc::O_CREAT | libc::O_EXCL,
            0o600 as libc::c_uint,
            1 as libc::c_uint,
        )
    };
    if first == libc::SEM_FAILED {
        return Err(format!("create: {}", io::Error::last_os_error()));
    }

    let backed = fs::read_dir("/dev/shm")
        .ok()
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .any(|entry| entry.file_name().to_string_lossy().contains("ap-sem-probe"));
    if !backed {
        // SAFETY: `first` is an open semaphore handle; `name` is static.
        unsafe {
            libc::sem_close(first);
            libc::sem_unlink(name.as_ptr());
        }
        return Err("no /dev/shm entry for ap-sem-probe".to_owned());
    }

    // SAFETY: `name` is a static NUL-terminated string; opening an existing
    // semaphore takes no extra variadic arguments.
    let second = unsafe { libc::sem_open(name.as_ptr(), 0) };
    if second == libc::SEM_FAILED {
        let error = io::Error::last_os_error();
        // SAFETY: `first` is an open semaphore handle; `name` is static.
        unsafe {
            libc::sem_close(first);
            libc::sem_unlink(name.as_ptr());
        }
        return Err(format!("open: {error}"));
    }

    let step = (|| -> Result<(), String> {
        // SAFETY: `first` and `second` are open semaphore handles.
        if unsafe { libc::sem_wait(first) } != 0 {
            return Err(format!("wait first: {}", io::Error::last_os_error()));
        }
        // SAFETY: `second` is an open semaphore handle.
        if unsafe { libc::sem_trywait(second) } == 0 {
            return Err("trywait on locked semaphore succeeded".to_owned());
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::EAGAIN) {
            return Err(format!("trywait: {error}"));
        }
        // SAFETY: `first` is an open semaphore handle.
        if unsafe { libc::sem_post(first) } != 0 {
            return Err(format!("post first: {}", io::Error::last_os_error()));
        }
        // SAFETY: `second` is an open semaphore handle.
        if unsafe { libc::sem_wait(second) } != 0 {
            return Err(format!("wait second: {}", io::Error::last_os_error()));
        }
        // SAFETY: `second` is an open semaphore handle.
        if unsafe { libc::sem_post(second) } != 0 {
            return Err(format!("post second: {}", io::Error::last_os_error()));
        }
        Ok(())
    })();

    // SAFETY: `second` is an open semaphore handle.
    let closed_second = unsafe { libc::sem_close(second) };
    // SAFETY: `first` is an open semaphore handle.
    let closed_first = unsafe { libc::sem_close(first) };
    // SAFETY: `name` is a static NUL-terminated string.
    let unlinked = unsafe { libc::sem_unlink(name.as_ptr()) };

    step?;
    if closed_second != 0 || closed_first != 0 {
        return Err(format!("close: {}", io::Error::last_os_error()));
    }
    if unlinked != 0 {
        return Err(format!("unlink: {}", io::Error::last_os_error()));
    }

    // SAFETY: `name` is a static NUL-terminated string.
    let after = unsafe { libc::sem_open(name.as_ptr(), 0) };
    if after != libc::SEM_FAILED {
        // SAFETY: close unexpected handle.
        unsafe { libc::sem_close(after) };
        return Err("open after unlink succeeded".to_owned());
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() != Some(libc::ENOENT) {
        return Err(format!("open after unlink: {error}"));
    }

    Ok("ok".to_owned())
}

#[cfg(target_os = "linux")]
fn fill_shm(name: &CStr, limit: usize, mib: usize) -> (usize, String) {
    // SAFETY: `name` is a NUL-terminated string.
    let fd = unsafe {
        libc::shm_open(
            name.as_ptr(),
            libc::O_CREAT | libc::O_EXCL | libc::O_RDWR,
            0o600,
        )
    };
    if fd < 0 {
        return (0, io::Error::last_os_error().to_string());
    }
    // SAFETY: `shm_open` returned a fresh file descriptor owned here.
    let file = unsafe { File::from_raw_fd(fd) };
    write_mib(file, limit, mib)
}

#[cfg(target_os = "linux")]
fn fill_file(path: &str, limit: usize, mib: usize) -> (usize, String) {
    let file = match File::create(path) {
        Ok(file) => file,
        Err(error) => return (0, error.to_string()),
    };
    write_mib(file, limit, mib)
}

#[cfg(target_os = "linux")]
fn write_mib(mut file: File, limit: usize, mib: usize) -> (usize, String) {
    let chunk = vec![0x5a; mib];
    for written in 0..limit {
        if let Err(error) = file.write_all(&chunk) {
            return (written, error.to_string());
        }
    }
    (limit, "none".to_owned())
}
