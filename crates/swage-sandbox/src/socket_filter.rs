//! A system-call filter for the connections Landlock does not see.
//!
//! Landlock refuses a TCP `connect` to a port, and nothing else that ends in
//! a TCP connection: a Multipath TCP or SMC socket falls back to plain TCP
//! when the other end speaks no more than that, TCP Fast Open connects in
//! the act of sending, and an `io_uring` opens sockets and sends without the
//! system calls a filter reads. Each would reach a port the policy refuses,
//! so a process whose ports are refused is also refused these. What asks for
//! one of them finds it unsupported, as on a kernel built without it, and
//! falls back to an ordinary TCP connection.

use swage_core::SandboxError;

/// One call a program is refused, and the error it is given.
struct Refusal {
    call: Call,
    when: When,
    errno: i32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Call {
    Socket,
    SendTo,
    SendMsg,
    SendMmsg,
    SetSockOpt,
    IoUringSetup,
    /// The one call 32-bit x86 reaches every socket operation through, with
    /// its arguments in memory where a filter cannot read them.
    AnySocketOperation,
}

/// The arguments a refusal applies to; a call's other uses go ahead.
#[derive(Clone, Copy)]
enum When {
    Always,
    /// The argument at the index has this value.
    Is(u32, u32),
    /// Both arguments have these values.
    Both((u32, u32), (u32, u32)),
    /// The argument at the index has any of these bits.
    Has(u32, u32),
}

const IPPROTO_SMC: u32 = 256;
const IPPROTO_MPTCP: u32 = 262;
const AF_INET: u32 = libc::AF_INET as u32;
const AF_INET6: u32 = libc::AF_INET6 as u32;
const AF_SMC: u32 = 43;
const MSG_FASTOPEN: u32 = 0x2000_0000;
const SOL_TCP: u32 = 6;
/// Turns a TCP socket into one another protocol carries, SMC among them. The
/// protocol's name is in memory, so its other use, TLS in the kernel, goes
/// with it.
const TCP_ULP: u32 = 31;

const fn socket_protocol(family: u32, protocol: u32) -> Refusal {
    Refusal {
        call: Call::Socket,
        when: When::Both((0, family), (2, protocol)),
        errno: libc::EPROTONOSUPPORT,
    }
}

const fn fast_open(call: Call, flags_argument: u32) -> Refusal {
    Refusal {
        call,
        when: When::Has(flags_argument, MSG_FASTOPEN),
        errno: libc::EOPNOTSUPP,
    }
}

const REFUSALS: &[Refusal] = &[
    socket_protocol(AF_INET, IPPROTO_MPTCP),
    socket_protocol(AF_INET6, IPPROTO_MPTCP),
    socket_protocol(AF_INET, IPPROTO_SMC),
    socket_protocol(AF_INET6, IPPROTO_SMC),
    Refusal {
        call: Call::Socket,
        when: When::Is(0, AF_SMC),
        errno: libc::EAFNOSUPPORT,
    },
    fast_open(Call::SendTo, 3),
    fast_open(Call::SendMsg, 2),
    fast_open(Call::SendMmsg, 3),
    Refusal {
        call: Call::SetSockOpt,
        when: When::Both((1, SOL_TCP), (2, TCP_ULP)),
        errno: libc::ENOPROTOOPT,
    },
    Refusal {
        call: Call::IoUringSetup,
        when: When::Always,
        errno: libc::ENOSYS,
    },
    Refusal {
        call: Call::AnySocketOperation,
        when: When::Always,
        errno: libc::ENOSYS,
    },
];

/// A system-call interface a program on this machine can use, by the
/// number the kernel gives each filtered call there.
struct Interface {
    audit_architecture: u32,
    numbers: &'static [(Call, u32)],
}

impl Interface {
    fn number(&self, call: Call) -> Option<u32> {
        self.numbers
            .iter()
            .find(|(named, _)| *named == call)
            .map(|(_, number)| *number)
    }
}

/// The interfaces of this build's processor, its 32-bit one included. A
/// processor with none listed has no filter, and [`available`] says so.
#[cfg(target_arch = "x86_64")]
const INTERFACES: &[Interface] = &[
    Interface {
        audit_architecture: NATIVE,
        numbers: &[
            (Call::Socket, 41),
            (Call::SendTo, 44),
            (Call::SendMsg, 46),
            (Call::SetSockOpt, 54),
            (Call::SendMmsg, 307),
            (Call::IoUringSetup, 425),
        ],
    },
    Interface {
        audit_architecture: 0x4000_0003,
        numbers: &[
            (Call::AnySocketOperation, 102),
            (Call::SendMmsg, 345),
            (Call::Socket, 359),
            (Call::SetSockOpt, 366),
            (Call::SendTo, 369),
            (Call::SendMsg, 370),
            (Call::IoUringSetup, 425),
        ],
    },
];
#[cfg(target_arch = "aarch64")]
const INTERFACES: &[Interface] = &[
    Interface {
        audit_architecture: NATIVE,
        numbers: &[
            (Call::Socket, 198),
            (Call::SendTo, 206),
            (Call::SetSockOpt, 208),
            (Call::SendMsg, 211),
            (Call::SendMmsg, 269),
            (Call::IoUringSetup, 425),
        ],
    },
    Interface {
        audit_architecture: 0x4000_0028,
        numbers: &[
            (Call::Socket, 281),
            (Call::SendTo, 290),
            (Call::SetSockOpt, 294),
            (Call::SendMsg, 296),
            (Call::SendMmsg, 374),
            (Call::IoUringSetup, 425),
        ],
    },
];
#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
const INTERFACES: &[Interface] = &[];

/// Set in the number of a call made through x86-64's x32 interface, which
/// shares the 64-bit one's architecture and numbers calls its own way.
#[cfg(target_arch = "x86_64")]
const X32_CALL: u32 = 0x4000_0000;

/// The interface this build's own programs use.
#[cfg(target_arch = "x86_64")]
pub(crate) const NATIVE: u32 = 0xC000_003E;
#[cfg(target_arch = "aarch64")]
pub(crate) const NATIVE: u32 = 0xC000_00B7;
#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
pub(crate) const NATIVE: u32 = 0;

// Offsets into the kernel's `struct seccomp_data`.
pub(crate) const NUMBER: u32 = 0;
pub(crate) const ARCHITECTURE: u32 = 4;
/// The low half of an argument, which is all the kernel reads of the
/// `int` arguments compared here. Every processor listed is little-endian.
pub(crate) const fn argument(index: u32) -> u32 {
    16 + index * 8
}

pub(crate) const LOAD: u16 = (libc::BPF_LD | libc::BPF_W | libc::BPF_ABS) as u16;
pub(crate) const JUMP_EQUAL: u16 = (libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K) as u16;
#[cfg(target_arch = "x86_64")]
const JUMP_AT_LEAST: u16 = (libc::BPF_JMP | libc::BPF_JGE | libc::BPF_K) as u16;
const JUMP_ANY_BIT: u16 = (libc::BPF_JMP | libc::BPF_JSET | libc::BPF_K) as u16;
pub(crate) const RETURN: u16 = (libc::BPF_RET | libc::BPF_K) as u16;

pub(crate) const fn step(code: u16, k: u32) -> libc::sock_filter {
    libc::sock_filter {
        code,
        jt: 0,
        jf: 0,
        k,
    }
}

/// Go on to the next step where the comparison holds, else past `skip` more.
pub(crate) const fn unless_skip(code: u16, k: u32, skip: u8) -> libc::sock_filter {
    libc::sock_filter {
        code,
        jt: 0,
        jf: skip,
        k,
    }
}

pub(crate) const fn refuse(errno: i32) -> libc::sock_filter {
    step(RETURN, libc::SECCOMP_RET_ERRNO | errno as u32)
}

/// The filter: each interface's refusals in turn, everything else allowed,
/// and a call through an interface not listed refused outright, since what
/// it asks for cannot be told.
fn program() -> Vec<libc::sock_filter> {
    let mut program = Vec::new();
    for interface in INTERFACES {
        let mut body = vec![step(LOAD, NUMBER)];
        #[cfg(target_arch = "x86_64")]
        if interface.audit_architecture == INTERFACES[0].audit_architecture {
            body.push(unless_skip(JUMP_AT_LEAST, X32_CALL, 1));
            body.push(refuse(libc::ENOSYS));
        }
        for refusal in REFUSALS {
            let Some(number) = interface.number(refusal.call) else {
                continue;
            };
            let mut checks: Vec<(u16, u32, u32)> = Vec::new();
            match refusal.when {
                When::Always => {}
                When::Is(index, value) => checks.push((JUMP_EQUAL, index, value)),
                When::Both(first, second) => {
                    checks.push((JUMP_EQUAL, first.0, first.1));
                    checks.push((JUMP_EQUAL, second.0, second.1));
                }
                When::Has(index, bits) => checks.push((JUMP_ANY_BIT, index, bits)),
            }
            // Each check is a load and a comparison, then the refusal.
            let mut left = checks.len() as u8 * 2 + 1;
            body.push(step(LOAD, NUMBER));
            body.push(unless_skip(JUMP_EQUAL, number, left));
            for (comparison, index, value) in checks {
                left -= 2;
                body.push(step(LOAD, argument(index)));
                body.push(unless_skip(comparison, value, left));
            }
            body.push(refuse(refusal.errno));
        }
        body.push(step(RETURN, libc::SECCOMP_RET_ALLOW));

        program.push(step(LOAD, ARCHITECTURE));
        program.push(unless_skip(
            JUMP_EQUAL,
            interface.audit_architecture,
            u8::try_from(body.len()).expect("an interface's refusals fit one jump"),
        ));
        program.extend(body);
    }
    program.push(refuse(libc::ENOSYS));
    program
}

/// Whether this build has a filter for its processor and this kernel takes
/// one.
pub(crate) fn available() -> bool {
    if INTERFACES.is_empty() {
        return false;
    }
    let action: u32 = libc::SECCOMP_RET_ERRNO;
    // Safety: the call reads the `u32` it is given a pointer to.
    let answer = unsafe {
        libc::syscall(
            libc::SYS_seccomp,
            libc::SECCOMP_GET_ACTION_AVAIL,
            0u32,
            &raw const action,
        )
    };
    answer == 0
}

/// Put this thread, and every thread and program it starts, under the
/// filter for good.
pub(crate) fn apply() -> Result<(), SandboxError> {
    install(program())
}

/// Put this thread, and every thread and program it starts, under `filter`.
pub(crate) fn install(mut filter: Vec<libc::sock_filter>) -> Result<(), SandboxError> {
    let failed = |step: &str| SandboxError::SpawnFailed {
        message: format!("{step} failed: {}", std::io::Error::last_os_error()),
    };
    // Safety: prctl() is safe to call with these arguments.
    if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } != 0 {
        return Err(failed("prctl(PR_SET_NO_NEW_PRIVS)"));
    }
    let program = libc::sock_fprog {
        len: u16::try_from(filter.len()).expect("the filter is a few dozen steps"),
        filter: filter.as_mut_ptr(),
    };
    // Safety: `program` points at `filter`, which outlives the call; the
    // kernel copies it.
    let answer = unsafe {
        libc::syscall(
            libc::SYS_seccomp,
            libc::SECCOMP_SET_MODE_FILTER,
            0u32,
            &raw const program,
        )
    };
    if answer != 0 {
        return Err(failed("seccomp(SECCOMP_SET_MODE_FILTER)"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Run the filter as the kernel does over one call.
    fn decide(architecture: u32, number: u32, arguments: [u32; 6]) -> u32 {
        let program = program();
        let (mut at, mut loaded) = (0usize, 0u32);
        loop {
            let step = &program[at];
            at += 1;
            let holds = match step.code {
                LOAD => {
                    loaded = match step.k {
                        NUMBER => number,
                        ARCHITECTURE => architecture,
                        offset => arguments[((offset - 16) / 8) as usize],
                    };
                    continue;
                }
                RETURN => return step.k,
                JUMP_EQUAL => loaded == step.k,
                JUMP_ANY_BIT => loaded & step.k != 0,
                #[cfg(target_arch = "x86_64")]
                JUMP_AT_LEAST => loaded >= step.k,
                code => panic!("unexpected step {code}"),
            };
            at += usize::from(if holds { step.jt } else { step.jf });
        }
    }

    fn refused(errno: i32) -> u32 {
        libc::SECCOMP_RET_ERRNO | errno as u32
    }

    #[test]
    fn every_interface_refuses_what_gets_round_a_refused_port_and_nothing_else() {
        const STREAM: u32 = libc::SOCK_STREAM as u32;
        for interface in INTERFACES {
            let run = |call, arguments| {
                decide(
                    interface.audit_architecture,
                    interface.number(call).unwrap(),
                    arguments,
                )
            };
            for family in [AF_INET, AF_INET6] {
                for protocol in [IPPROTO_MPTCP, IPPROTO_SMC] {
                    assert_eq!(
                        run(Call::Socket, [family, STREAM, protocol, 0, 0, 0]),
                        refused(libc::EPROTONOSUPPORT)
                    );
                }
                for protocol in [0, 6, 17] {
                    assert_eq!(
                        run(Call::Socket, [family, STREAM, protocol, 0, 0, 0]),
                        libc::SECCOMP_RET_ALLOW
                    );
                }
            }
            assert_eq!(
                run(Call::Socket, [AF_SMC, STREAM, 0, 0, 0, 0]),
                refused(libc::EAFNOSUPPORT)
            );
            assert_eq!(
                run(Call::Socket, [libc::AF_UNIX as u32, STREAM, 0, 0, 0, 0]),
                libc::SECCOMP_RET_ALLOW
            );
            for (call, flags) in [(Call::SendTo, 3), (Call::SendMsg, 2), (Call::SendMmsg, 3)] {
                let mut arguments = [0; 6];
                arguments[flags] = libc::MSG_NOSIGNAL as u32;
                assert_eq!(run(call, arguments), libc::SECCOMP_RET_ALLOW);
                arguments[flags] |= MSG_FASTOPEN;
                assert_eq!(run(call, arguments), refused(libc::EOPNOTSUPP));
            }
            assert_eq!(
                run(Call::SetSockOpt, [3, SOL_TCP, TCP_ULP, 0, 0, 0]),
                refused(libc::ENOPROTOOPT)
            );
            assert_eq!(
                run(Call::SetSockOpt, [3, SOL_TCP, 1, 0, 0, 0]),
                libc::SECCOMP_RET_ALLOW
            );
            assert_eq!(run(Call::IoUringSetup, [0; 6]), refused(libc::ENOSYS));
        }
    }

    #[test]
    fn a_call_through_an_interface_that_cannot_be_read_is_refused() {
        assert_eq!(decide(0x1234, 1, [0; 6]), refused(libc::ENOSYS));
        #[cfg(target_arch = "x86_64")]
        {
            let native = INTERFACES[0].audit_architecture;
            assert_eq!(
                decide(native, X32_CALL | 0x29, [0; 6]),
                refused(libc::ENOSYS)
            );
            assert_eq!(decide(native, 0, [0; 6]), libc::SECCOMP_RET_ALLOW);
            // 32-bit x86's combined socket call.
            assert_eq!(
                decide(INTERFACES[1].audit_architecture, 102, [1, 0, 0, 0, 0, 0]),
                refused(libc::ENOSYS)
            );
        }
    }
}
