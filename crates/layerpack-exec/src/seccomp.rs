//! Seccomp filter for hardened steps, after Docker's default profile (moby `profiles/seccomp/default.json`)
//! for a process without CAP_SYS_ADMIN: no new namespaces, mounts, keyrings, BPF, kernel modules,
//! ptrace, clock changes, io_uring, terminal input injection or vsock sockets. Most of these already
//! fail without the dropped capabilities; the filter is what stops a step from creating a user
//! namespace and getting them all back inside it.

use libc::{c_long, sock_filter};

#[cfg(target_arch = "x86_64")]
const AUDIT_ARCH: u32 = 0xc000_003e;
#[cfg(target_arch = "aarch64")]
const AUDIT_ARCH: u32 = 0xc000_00b7;
#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
compile_error!("the step seccomp filter needs the AUDIT_ARCH value of this architecture");

const BLOCKED: &[c_long] = &[
    libc::SYS_keyctl,
    libc::SYS_add_key,
    libc::SYS_request_key,
    libc::SYS_bpf,
    libc::SYS_userfaultfd,
    libc::SYS_perf_event_open,
    libc::SYS_kexec_load,
    libc::SYS_kexec_file_load,
    libc::SYS_open_by_handle_at,
    libc::SYS_init_module,
    libc::SYS_finit_module,
    libc::SYS_delete_module,
    libc::SYS_mount,
    libc::SYS_umount2,
    libc::SYS_pivot_root,
    libc::SYS_move_mount,
    libc::SYS_open_tree,
    libc::SYS_fsopen,
    libc::SYS_fsconfig,
    libc::SYS_fsmount,
    libc::SYS_fspick,
    libc::SYS_mount_setattr,
    libc::SYS_setns,
    libc::SYS_unshare,
    libc::SYS_ptrace,
    libc::SYS_process_vm_readv,
    libc::SYS_process_vm_writev,
    libc::SYS_swapon,
    libc::SYS_swapoff,
    libc::SYS_reboot,
    libc::SYS_syslog,
    libc::SYS_acct,
    libc::SYS_settimeofday,
    libc::SYS_clock_settime,
    libc::SYS_io_uring_setup,
    libc::SYS_io_uring_enter,
    libc::SYS_io_uring_register,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_iopl,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_ioperm,
];

/// CLONE_NEWNS | NEWCGROUP | NEWUTS | NEWIPC | NEWUSER | NEWPID | NEWNET, as in Docker's profile.
/// CLONE_NEWTIME (0x80) overlaps the exit signal byte of `clone` and only works with `clone3`.
const CLONE_NAMESPACES: u32 = 0x7e02_0000;
/// The x32 ABI on x86_64 reuses AUDIT_ARCH_X86_64 with this bit set in the syscall number.
const X32_SYSCALL_BIT: u32 = 0x4000_0000;

// Offsets in `struct seccomp_data`; args[0] is little-endian on both architectures.
const NR: u32 = 0;
const ARCH: u32 = 4;
const ARG0_LOW: u32 = 16;
const ARG1_LOW: u32 = 24;

const LD: u16 = (libc::BPF_LD | libc::BPF_W | libc::BPF_ABS) as u16;
const JEQ: u16 = (libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K) as u16;
const JGE: u16 = (libc::BPF_JMP | libc::BPF_JGE | libc::BPF_K) as u16;
const JSET: u16 = (libc::BPF_JMP | libc::BPF_JSET | libc::BPF_K) as u16;
const RET: u16 = (libc::BPF_RET | libc::BPF_K) as u16;

const HEAD: usize = 4;
const TAIL: usize = 16;
const LEN: usize = HEAD + BLOCKED.len() + TAIL;

const fn op(code: u16, k: u32, jt: usize, jf: usize) -> sock_filter {
    assert!(jt <= u8::MAX as usize && jf <= u8::MAX as usize);
    sock_filter {
        code,
        jt: jt as u8,
        jf: jf as u8,
        k,
    }
}

/// Jumps are relative to the next instruction: `to(from, target)` is the offset from `from` to `target`.
const fn to(from: usize, target: usize) -> usize {
    target - from - 1
}

const fn build() -> [sock_filter; LEN] {
    let allow = LEN - 5;
    let eperm = LEN - 4;
    let enosys = LEN - 3;
    let eafnosupport = LEN - 2;
    let kill = LEN - 1;
    let mut f = [op(0, 0, 0, 0); LEN];
    f[0] = op(LD, ARCH, 0, 0);
    f[1] = op(JEQ, AUDIT_ARCH, 0, to(1, kill));
    f[2] = op(LD, NR, 0, 0);
    f[3] = op(JGE, X32_SYSCALL_BIT, to(3, eperm), 0);
    let mut i = 0;
    while i < BLOCKED.len() {
        let at = HEAD + i;
        f[at] = op(JEQ, BLOCKED[i] as u32, to(at, eperm), 0);
        i += 1;
    }
    let at = HEAD + BLOCKED.len();
    f[at] = op(JEQ, libc::SYS_clone3 as u32, to(at, enosys), 0);
    f[at + 1] = op(JEQ, libc::SYS_clone as u32, 0, to(at + 1, at + 4));
    f[at + 2] = op(LD, ARG0_LOW, 0, 0);
    f[at + 3] = op(JSET, CLONE_NAMESPACES, to(at + 3, eperm), to(at + 3, allow));
    f[at + 4] = op(JEQ, libc::SYS_ioctl as u32, 0, to(at + 4, at + 8));
    f[at + 5] = op(LD, ARG1_LOW, 0, 0);
    f[at + 6] = op(JEQ, libc::TIOCSTI as u32, to(at + 6, eperm), 0);
    f[at + 7] = op(JEQ, libc::TIOCLINUX as u32, to(at + 7, eperm), to(at + 7, allow));
    f[at + 8] = op(JEQ, libc::SYS_socket as u32, 0, to(at + 8, allow));
    f[at + 9] = op(LD, ARG0_LOW, 0, 0);
    f[at + 10] = op(
        JEQ,
        libc::AF_VSOCK as u32,
        to(at + 10, eafnosupport),
        to(at + 10, allow),
    );
    f[allow] = op(RET, libc::SECCOMP_RET_ALLOW, 0, 0);
    f[eperm] = op(RET, libc::SECCOMP_RET_ERRNO | libc::EPERM as u32, 0, 0);
    // glibc and musl fall back to `clone`, whose flags a classic filter can read (clone3 passes a pointer).
    f[enosys] = op(RET, libc::SECCOMP_RET_ERRNO | libc::ENOSYS as u32, 0, 0);
    f[eafnosupport] = op(RET, libc::SECCOMP_RET_ERRNO | libc::EAFNOSUPPORT as u32, 0, 0);
    f[kill] = op(RET, libc::SECCOMP_RET_KILL_PROCESS, 0, 0);
    f
}

static FILTER: [sock_filter; LEN] = build();

/// Installs the filter on the calling thread. Needs `PR_SET_NO_NEW_PRIVS` (set by `drop_caps`) and
/// must come after every mount the step setup makes: call it right before exec.
pub(crate) fn install() -> std::io::Result<()> {
    let prog = libc::sock_fprog {
        len: LEN as u16,
        filter: FILTER.as_ptr() as *mut sock_filter,
    };
    crate::check(unsafe {
        libc::prctl(
            libc::PR_SET_SECCOMP,
            libc::SECCOMP_MODE_FILTER as libc::c_ulong,
            &prog as *const libc::sock_fprog,
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const EPERM: u32 = libc::SECCOMP_RET_ERRNO | libc::EPERM as u32;

    fn verdict_on(arch: u32, nr: u32, args: [u64; 6]) -> u32 {
        let mut data = [0u8; 64];
        data[NR as usize..][..4].copy_from_slice(&nr.to_ne_bytes());
        data[ARCH as usize..][..4].copy_from_slice(&arch.to_ne_bytes());
        for (i, a) in args.iter().enumerate() {
            data[16 + 8 * i..][..8].copy_from_slice(&a.to_ne_bytes());
        }
        let mut acc = 0u32;
        let mut pc = 0usize;
        loop {
            let ins = FILTER[pc];
            pc += 1;
            let jump = |taken: bool| usize::from(if taken { ins.jt } else { ins.jf });
            match ins.code {
                LD => acc = u32::from_ne_bytes(data[ins.k as usize..][..4].try_into().unwrap()),
                JEQ => pc += jump(acc == ins.k),
                JGE => pc += jump(acc >= ins.k),
                JSET => pc += jump(acc & ins.k != 0),
                RET => return ins.k,
                other => panic!("unexpected instruction {other:#x}"),
            }
        }
    }

    fn verdict(nr: c_long, args: [u64; 6]) -> u32 {
        verdict_on(AUDIT_ARCH, nr as u32, args)
    }

    #[test]
    fn the_filter_is_a_valid_program() {
        assert_eq!(FILTER[LEN - 1].code, RET);
        for (at, ins) in FILTER.iter().enumerate() {
            if matches!(ins.code, JEQ | JGE | JSET) {
                assert!(at + 1 + (ins.jt as usize) < LEN && at + 1 + (ins.jf as usize) < LEN);
            }
        }
    }

    #[test]
    fn what_was_blocked_stays_blocked() {
        for nr in BLOCKED {
            assert_eq!(verdict(*nr, [0; 6]), EPERM, "syscall {nr}");
        }
        assert_eq!(
            verdict(libc::SYS_clone3, [0; 6]),
            libc::SECCOMP_RET_ERRNO | libc::ENOSYS as u32
        );
        assert_eq!(
            verdict(libc::SYS_clone, [libc::CLONE_NEWUSER as u64, 0, 0, 0, 0, 0]),
            EPERM
        );
        assert_eq!(
            verdict(libc::SYS_clone, [libc::SIGCHLD as u64, 0, 0, 0, 0, 0]),
            libc::SECCOMP_RET_ALLOW
        );
        assert_eq!(verdict(libc::SYS_read, [0; 6]), libc::SECCOMP_RET_ALLOW);
        assert_eq!(verdict(libc::SYS_execve, [0; 6]), libc::SECCOMP_RET_ALLOW);
        assert_eq!(verdict_on(AUDIT_ARCH, X32_SYSCALL_BIT | 1, [0; 6]), EPERM);
        assert_eq!(
            verdict_on(0x4000_0003, libc::SYS_read as u32, [0; 6]),
            libc::SECCOMP_RET_KILL_PROCESS
        );
    }

    #[test]
    fn io_uring_terminal_injection_and_vsock_are_blocked() {
        for nr in [
            libc::SYS_io_uring_setup,
            libc::SYS_io_uring_enter,
            libc::SYS_io_uring_register,
        ] {
            assert_eq!(verdict(nr, [0; 6]), EPERM, "syscall {nr}");
        }
        for request in [libc::TIOCSTI, libc::TIOCLINUX].map(|r| u64::from(r as u32)) {
            assert_eq!(verdict(libc::SYS_ioctl, [0, request, 0, 0, 0, 0]), EPERM);
            assert_eq!(
                verdict(libc::SYS_ioctl, [0, request | (0xdead_beef << 32), 0, 0, 0, 0]),
                EPERM
            );
        }
        for request in [libc::TCGETS, libc::TIOCGWINSZ, libc::FIONREAD].map(|r| u64::from(r as u32)) {
            assert_eq!(
                verdict(libc::SYS_ioctl, [0, request, 0, 0, 0, 0]),
                libc::SECCOMP_RET_ALLOW
            );
        }
        assert_eq!(
            verdict(libc::SYS_socket, [libc::AF_VSOCK as u64, 1, 0, 0, 0, 0]),
            libc::SECCOMP_RET_ERRNO | libc::EAFNOSUPPORT as u32
        );
        for family in [libc::AF_UNIX, libc::AF_INET, libc::AF_INET6, libc::AF_NETLINK] {
            assert_eq!(
                verdict(libc::SYS_socket, [family as u64, 1, 0, 0, 0, 0]),
                libc::SECCOMP_RET_ALLOW
            );
        }
        assert_eq!(
            verdict(libc::SYS_socketpair, [libc::AF_UNIX as u64, 1, 0, 0, 0, 0]),
            libc::SECCOMP_RET_ALLOW
        );
    }
}
