//! Linux's numbers, which the guest speaks whatever its host is, and the
//! host's for each of them. Every file's attributes and every directory entry
//! has Linux's already, as [`sys`](crate::sys) gives them.

// The flags of an `OPEN` or a `CREATE`.
pub const O_ACCMODE: i32 = 0o3;
pub const O_WRONLY: i32 = 0o1;
pub const O_EXCL: i32 = 0o200;
pub const O_TRUNC: i32 = 0o1000;
pub const O_APPEND: i32 = 0o2000;

// A file's kind, in its mode.
pub const S_IFMT: u32 = 0o170_000;
pub const S_IFDIR: u32 = 0o040_000;
pub const S_IFREG: u32 = 0o100_000;
pub const S_IFLNK: u32 = 0o120_000;

// The flags of a `RENAME2`.
pub const RENAME_NOREPLACE: u32 = 1;
pub const RENAME_EXCHANGE: u32 = 2;

// The kinds of a file lock.
pub const F_RDLCK: u32 = 0;
pub const F_WRLCK: u32 = 1;
pub const F_UNLCK: u32 = 2;

/// A device, from its major and minor, as Linux's `new_encode_dev` packs them.
pub fn device(major: u32, minor: u32) -> u32 {
    (minor & 0xff) | (major << 8) | ((minor & !0xff) << 12)
}

/// The host's flags for the guest's. Access mode 3 asks for both permissions
/// and grants neither, so it opens for reading and writing. Flags that aren't
/// above have none.
pub fn host_flags(flags: i32) -> i32 {
    let access = match flags & O_ACCMODE {
        0 => libc::O_RDONLY,
        O_WRONLY => libc::O_WRONLY,
        _ => libc::O_RDWR,
    };
    [(O_EXCL, libc::O_EXCL), (O_APPEND, libc::O_APPEND)]
        .into_iter()
        .filter(|(guest, _)| flags & guest != 0)
        .fold(access, |flags, (_, host)| flags | host)
}

/// The host's kind of a lock for the guest's, if it is one.
pub fn host_lock(kind: u32) -> Option<libc::c_short> {
    let kind = match kind {
        F_RDLCK => libc::F_RDLCK,
        F_WRLCK => libc::F_WRLCK,
        F_UNLCK => libc::F_UNLCK,
        _ => return None,
    };
    #[allow(
        clippy::unnecessary_cast,
        reason = "`libc` has it as a `c_int` on Linux, and as a `c_short` on macOS"
    )]
    Some(kind as libc::c_short)
}

/// The guest's kind of a lock for the host's.
pub fn guest_lock(kind: libc::c_short) -> u32 {
    [F_RDLCK, F_WRLCK]
        .into_iter()
        .find(|&guest| host_lock(guest) == Some(kind))
        .unwrap_or(F_UNLCK)
}

/// The guest's number for the error that the host's call gave.
#[cfg(target_os = "linux")]
pub fn guest_error(error: i32) -> i32 {
    error
}

/// The guest's number for the error that the host's call gave. An error that
/// Linux has no name for is `EIO`.
#[cfg(target_os = "macos")]
pub fn guest_error(error: i32) -> i32 {
    match error {
        libc::EDEADLK => 35,
        // The first numbers are the same on both.
        1..=34 => error,
        libc::EAGAIN => 11,
        libc::EINPROGRESS => 115,
        libc::EALREADY => 114,
        libc::ENOTSUP | libc::EOPNOTSUPP => 95,
        libc::ENETDOWN => 100,
        libc::ENETUNREACH => 101,
        libc::ECONNABORTED => 103,
        libc::ECONNRESET => 104,
        libc::ENOBUFS => 105,
        libc::ENOTCONN => 107,
        libc::ETIMEDOUT => 110,
        libc::ECONNREFUSED => 111,
        libc::ELOOP => 40,
        libc::ENAMETOOLONG => 36,
        libc::EHOSTDOWN => 112,
        libc::EHOSTUNREACH => 113,
        libc::ENOTEMPTY => 39,
        libc::EUSERS => 87,
        libc::EDQUOT => 122,
        libc::ESTALE => 116,
        libc::EREMOTE => 66,
        libc::ENOLCK => 37,
        libc::ENOSYS => 38,
        // A change to a file of a kind that can't take it.
        libc::EFTYPE => 22,
        libc::EOVERFLOW => 75,
        libc::ECANCELED => 125,
        libc::EILSEQ => 84,
        libc::ENOATTR | libc::ENODATA => 61,
        libc::EBADMSG => 74,
        libc::EPROTO => 71,
        _ => 5,
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn each_number_is_linux_s() {
        let flags = [O_ACCMODE, O_WRONLY, O_EXCL, O_TRUNC, O_APPEND];
        let linux = [
            libc::O_ACCMODE,
            libc::O_WRONLY,
            libc::O_EXCL,
            libc::O_TRUNC,
            libc::O_APPEND,
        ];
        assert_eq!(flags, linux);
        let kinds = [S_IFMT, S_IFDIR, S_IFREG, S_IFLNK];
        let linux = [libc::S_IFMT, libc::S_IFDIR, libc::S_IFREG, libc::S_IFLNK];
        assert_eq!(kinds, linux);
        let renames = [RENAME_NOREPLACE, RENAME_EXCHANGE];
        assert_eq!(renames, [libc::RENAME_NOREPLACE, libc::RENAME_EXCHANGE]);
        for (guest, host) in [
            (F_RDLCK, libc::F_RDLCK),
            (F_WRLCK, libc::F_WRLCK),
            (F_UNLCK, libc::F_UNLCK),
        ] {
            assert_eq!(guest as i32, host);
            assert_eq!(host_lock(guest), Some(host as libc::c_short));
            assert_eq!(guest_lock(host as libc::c_short), guest);
        }
    }
}
