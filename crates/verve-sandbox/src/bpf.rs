//! Classic BPF (cBPF) seccomp filter builder shared by `linux.rs` and cross-platform unit tests.
//!
//! Keeping filter generation decoupled from `libc::SYS_*` constants allows deterministic bytecode
//! verification on macOS and Windows hosts in addition to native Linux kernel enforcement.

pub(crate) const SECCOMP_RET_ERRNO: u32 = 0x0005_0000;
pub(crate) const SECCOMP_RET_ALLOW: u32 = 0x7fff_0000;

const BPF_LD: u16 = 0x00;
const BPF_W: u16 = 0x00;
const BPF_ABS: u16 = 0x20;
const BPF_JMP: u16 = 0x05;
const BPF_JA: u16 = 0x00;
const BPF_JEQ: u16 = 0x10;
const BPF_K: u16 = 0x00;
const BPF_RET: u16 = 0x06;

const OFFSET_NR: u32 = 0;
const OFFSET_ARCH: u32 = 4;
const OFFSET_ARG0_LOW: u32 = 16;

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SockFilter {
    pub(crate) code: u16,
    pub(crate) jt: u8,
    pub(crate) jf: u8,
    pub(crate) k: u32,
}

const fn bpf_stmt(code: u16, k: u32) -> SockFilter {
    SockFilter {
        code,
        jt: 0,
        jf: 0,
        k,
    }
}

const fn bpf_jump(code: u16, k: u32, jt: u8, jf: u8) -> SockFilter {
    SockFilter { code, jt, jf, k }
}

/// Builds a classic BPF seccomp filter that:
/// 1. Verifies `seccomp_data.arch == expected_arch`, returning `EPERM` otherwise.
/// 2. Rejects every syscall number in `blocked_syscalls` with `EPERM`.
/// 3. For `socket_nr`, rejects any `domain` (arg0 low 32 bits) in `blocked_families` with `EPERM`.
/// 4. Allows everything else.
pub(crate) fn build_seccomp_filter(
    expected_arch: u32,
    blocked_syscalls: &[u32],
    socket_nr: u32,
    blocked_families: &[u32],
    eperm: u32,
) -> Vec<SockFilter> {
    let deny = SECCOMP_RET_ERRNO | (eperm & 0xffff);
    let mut filter = Vec::with_capacity(blocked_syscalls.len() * 2 + blocked_families.len() + 10);

    // 1. Validate syscall ABI architecture.
    filter.push(bpf_stmt(BPF_LD | BPF_W | BPF_ABS, OFFSET_ARCH));
    filter.push(bpf_jump(BPF_JMP | BPF_JEQ | BPF_K, expected_arch, 1, 0));
    filter.push(bpf_stmt(BPF_RET | BPF_K, deny));

    // 2. Reject privileged / escape syscalls.
    filter.push(bpf_stmt(BPF_LD | BPF_W | BPF_ABS, OFFSET_NR));
    for &nr in blocked_syscalls {
        filter.push(bpf_jump(BPF_JMP | BPF_JEQ | BPF_K, nr, 0, 1));
        filter.push(bpf_stmt(BPF_RET | BPF_K, deny));
    }

    // 3. Reject blocked `socket(domain, ...)` address families.
    if !blocked_families.is_empty() {
        // Non-socket syscalls jump past: LD ARG0 (1) + family checks (N) + JA (1) + RET deny (1).
        let skip = u8::try_from(blocked_families.len() + 3).unwrap_or(u8::MAX);
        filter.push(bpf_jump(BPF_JMP | BPF_JEQ | BPF_K, socket_nr, 0, skip));
        filter.push(bpf_stmt(BPF_LD | BPF_W | BPF_ABS, OFFSET_ARG0_LOW));
        for (idx, &family) in blocked_families.iter().enumerate() {
            // Matched family jumps past remaining family checks AND `JA 1` directly onto `RET deny`.
            let to_deny = u8::try_from(blocked_families.len() - idx).unwrap_or(u8::MAX);
            filter.push(bpf_jump(BPF_JMP | BPF_JEQ | BPF_K, family, to_deny, 0));
        }
        // No blocked family matched: unconditionally skip `RET deny` onto `RET ALLOW`.
        filter.push(bpf_stmt(BPF_JMP | BPF_JA, 1));
        filter.push(bpf_stmt(BPF_RET | BPF_K, deny));
    }

    filter.push(bpf_stmt(BPF_RET | BPF_K, SECCOMP_RET_ALLOW));
    filter
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_ARCH: u32 = 0xC000_003E;
    const TEST_EPERM: u32 = 1;
    const TEST_SOCKET: u32 = 41;
    const TEST_PTRACE: u32 = 101;
    const TEST_IO_URING_SETUP: u32 = 425;
    const TEST_READ: u32 = 0;
    const TEST_AF_UNIX: u32 = 1;
    const TEST_AF_INET: u32 = 2;
    const TEST_AF_INET6: u32 = 10;
    const TEST_AF_NETLINK: u32 = 16;

    /// Minimal faithful classic-BPF interpreter over `seccomp_data` (nr, arch, arg0_low).
    fn eval_bpf(filter: &[SockFilter], arch: u32, nr: u32, arg0_low: u32) -> u32 {
        let mut pc = 0usize;
        let mut acc = 0u32;
        for _ in 0..filter.len() + 1 {
            let ins = filter[pc];
            pc += 1;
            match ins.code {
                c if c == (BPF_LD | BPF_W | BPF_ABS) => {
                    acc = match ins.k {
                        OFFSET_NR => nr,
                        OFFSET_ARCH => arch,
                        OFFSET_ARG0_LOW => arg0_low,
                        other => panic!("unexpected seccomp_data offset: {other}"),
                    };
                }
                c if c == (BPF_JMP | BPF_JEQ | BPF_K) => {
                    pc += if acc == ins.k {
                        ins.jt as usize
                    } else {
                        ins.jf as usize
                    };
                }
                c if c == (BPF_JMP | BPF_JA) => {
                    pc += ins.k as usize;
                }
                c if c == (BPF_RET | BPF_K) => return ins.k,
                other => panic!("unexpected BPF opcode: {other:#x}"),
            }
        }
        panic!("BPF program did not terminate");
    }

    #[test]
    fn seccomp_bpf_blocks_arch_mismatch_syscalls_and_all_listed_socket_families() {
        let deny = SECCOMP_RET_ERRNO | TEST_EPERM;
        let filter = build_seccomp_filter(
            TEST_ARCH,
            &[TEST_PTRACE, TEST_IO_URING_SETUP],
            TEST_SOCKET,
            &[TEST_AF_INET, TEST_AF_INET6, TEST_AF_UNIX],
            TEST_EPERM,
        );

        // Wrong architecture is denied even for benign syscalls.
        assert_eq!(eval_bpf(&filter, 0x4000_0003, TEST_READ, 0), deny);
        // Blocked syscalls are denied.
        assert_eq!(eval_bpf(&filter, TEST_ARCH, TEST_PTRACE, 0), deny);
        assert_eq!(eval_bpf(&filter, TEST_ARCH, TEST_IO_URING_SETUP, 0), deny);
        // Normal syscalls are allowed.
        assert_eq!(
            eval_bpf(&filter, TEST_ARCH, TEST_READ, 0),
            SECCOMP_RET_ALLOW
        );
        // Every blocked socket family must hit `RET deny`, not fall through!
        assert_eq!(
            eval_bpf(&filter, TEST_ARCH, TEST_SOCKET, TEST_AF_INET),
            deny
        );
        assert_eq!(
            eval_bpf(&filter, TEST_ARCH, TEST_SOCKET, TEST_AF_INET6),
            deny
        );
        assert_eq!(
            eval_bpf(&filter, TEST_ARCH, TEST_SOCKET, TEST_AF_UNIX),
            deny
        );
        // Unlisted socket families (including edge value `u32::MAX`) are allowed.
        assert_eq!(
            eval_bpf(&filter, TEST_ARCH, TEST_SOCKET, TEST_AF_NETLINK),
            SECCOMP_RET_ALLOW
        );
        assert_eq!(
            eval_bpf(&filter, TEST_ARCH, TEST_SOCKET, u32::MAX),
            SECCOMP_RET_ALLOW
        );
    }

    #[test]
    fn seccomp_bpf_with_single_blocked_family_only_denies_that_family() {
        let deny = SECCOMP_RET_ERRNO | TEST_EPERM;
        let filter = build_seccomp_filter(
            TEST_ARCH,
            &[TEST_PTRACE],
            TEST_SOCKET,
            &[TEST_AF_UNIX],
            TEST_EPERM,
        );
        assert_eq!(
            eval_bpf(&filter, TEST_ARCH, TEST_SOCKET, TEST_AF_UNIX),
            deny
        );
        assert_eq!(
            eval_bpf(&filter, TEST_ARCH, TEST_SOCKET, TEST_AF_INET),
            SECCOMP_RET_ALLOW
        );
        assert_eq!(
            eval_bpf(&filter, TEST_ARCH, TEST_SOCKET, TEST_AF_INET6),
            SECCOMP_RET_ALLOW
        );
        assert_eq!(
            eval_bpf(&filter, TEST_ARCH, TEST_READ, 0),
            SECCOMP_RET_ALLOW
        );
    }

    #[test]
    fn seccomp_bpf_with_no_blocked_families_allows_sockets() {
        let deny = SECCOMP_RET_ERRNO | TEST_EPERM;
        let filter = build_seccomp_filter(TEST_ARCH, &[TEST_PTRACE], TEST_SOCKET, &[], TEST_EPERM);
        assert_eq!(eval_bpf(&filter, TEST_ARCH, TEST_PTRACE, 0), deny);
        assert_eq!(
            eval_bpf(&filter, TEST_ARCH, TEST_SOCKET, TEST_AF_INET),
            SECCOMP_RET_ALLOW
        );
    }
}
