//! The system calls refused to a command that may only look
//! ([`crate::LookOnly`]).
//!
//! Landlock keeps such a command from opening anything to write in, and has
//! no rule for what changes a file without opening it so: its permissions,
//! owner, times, attributes and flags. Nor has it one for a socket of every
//! kind. Each is a system call, so a filter of them refuses it.

use swage_core::SandboxError;

use crate::socket_filter::{
    ARCHITECTURE, JUMP_EQUAL, LOAD, NATIVE, NUMBER, RETURN, argument, install, refuse, step,
    unless_skip,
};

/// The `ioctl` requests that set a file's flags, as `chattr` does.
const SETS_FLAGS: [u32; 3] = [0x4008_6602, 0x4004_6602, 0x401c_5820];

/// Calls that change a file through its name or an open file, whatever it was
/// opened for.
const CHANGES_A_FILE: &[libc::c_long] = &[
    #[cfg(target_arch = "x86_64")]
    libc::SYS_chmod,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_chown,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_lchown,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_utime,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_utimes,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_futimesat,
    libc::SYS_fchmod,
    libc::SYS_fchmodat,
    libc::SYS_fchown,
    libc::SYS_fchownat,
    libc::SYS_utimensat,
    libc::SYS_truncate,
    libc::SYS_setxattr,
    libc::SYS_lsetxattr,
    libc::SYS_fsetxattr,
    libc::SYS_removexattr,
    libc::SYS_lremovexattr,
    libc::SYS_fremovexattr,
    // Numbered alike on every processor: `fchmodat2`, `setxattrat`,
    // `removexattrat` and `file_setattr`.
    452,
    463,
    466,
    469,
];

fn program() -> Vec<libc::sock_filter> {
    let mut program = vec![
        step(LOAD, ARCHITECTURE),
        // A program built for another interface numbers its calls another
        // way, so what it asks for cannot be told.
        unless_skip(JUMP_EQUAL, NATIVE, 1),
        step((libc::BPF_JMP | libc::BPF_JA) as u16, 1),
        refuse(libc::ENOSYS),
        step(LOAD, NUMBER),
    ];
    let refused = CHANGES_A_FILE
        .iter()
        .map(|call| (*call, libc::EROFS))
        // The second opens sockets without the first.
        .chain([
            (libc::SYS_socket, libc::EACCES),
            (libc::SYS_io_uring_setup, libc::ENOSYS),
        ]);
    for (call, errno) in refused {
        program.push(unless_skip(JUMP_EQUAL, number(call), 1));
        program.push(refuse(errno));
    }
    program.push(unless_skip(
        JUMP_EQUAL,
        number(libc::SYS_ioctl),
        SETS_FLAGS.len() as u8 * 2 + 1,
    ));
    program.push(step(LOAD, argument(1)));
    for request in SETS_FLAGS {
        program.push(unless_skip(JUMP_EQUAL, request, 1));
        program.push(refuse(libc::EROFS));
    }
    program.push(step(RETURN, libc::SECCOMP_RET_ALLOW));
    program
}

fn number(call: libc::c_long) -> u32 {
    u32::try_from(call).expect("a system call's number is small")
}

/// Put this thread, and every program it starts, under the filter for good.
pub(crate) fn apply() -> Result<(), SandboxError> {
    install(program())
}
