//! A host that refuses a system call, for a test of what `ap` does there.

use std::io;

/// Makes this process, and each one it starts, get `errno` from `call`, and
/// do nothing else. A test gives it to `pre_exec`, as it only makes system
/// calls.
pub fn refuse_call(call: libc::c_long, errno: i32) -> io::Result<()> {
    let refused = libc::SECCOMP_RET_ERRNO | errno as u32;
    // SAFETY: these only build instructions.
    let mut filter = unsafe {
        [
            // The call's number, which is the first word that a filter reads.
            libc::BPF_STMT((libc::BPF_LD | libc::BPF_W | libc::BPF_ABS) as u16, 0),
            libc::BPF_JUMP(
                (libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K) as u16,
                call as u32,
                0,
                1,
            ),
            libc::BPF_STMT((libc::BPF_RET | libc::BPF_K) as u16, refused),
            libc::BPF_STMT(
                (libc::BPF_RET | libc::BPF_K) as u16,
                libc::SECCOMP_RET_ALLOW,
            ),
        ]
    };
    let program = libc::sock_fprog {
        len: filter.len() as u16,
        filter: filter.as_mut_ptr(),
    };
    // SAFETY: both calls match the kernel's signatures, and `program` and the
    // filter it points to outlive the last one, which copies them.
    let installed = unsafe {
        libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) == 0
            && libc::prctl(
                libc::PR_SET_SECCOMP,
                libc::SECCOMP_MODE_FILTER,
                &raw const program,
            ) == 0
    };
    match installed {
        true => Ok(()),
        false => Err(io::Error::last_os_error()),
    }
}
