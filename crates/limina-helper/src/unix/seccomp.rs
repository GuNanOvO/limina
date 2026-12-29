//! Seccomp policy for the privileged Linux input helper.
//!
//! The policy is intentionally narrow: the helper only needs the Linux input
//! subsystem (`EVIOC*`), uinput (`UI_*`), and the process/runtime syscalls it
//! already uses. A small set of post-exploitation syscalls is denied outright,
//! and every `ioctl` request is checked against an explicit table before the
//! kernel sees it. The filter is installed before the Tokio runtime creates
//! worker threads, so every thread inherits it.

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
compile_error!("limina-helper seccomp policy supports x86_64 and aarch64 Linux only");

#[cfg(target_arch = "x86_64")]
const AUDIT_ARCH_NATIVE: u32 = 0xC000_003E;
#[cfg(target_arch = "aarch64")]
const AUDIT_ARCH_NATIVE: u32 = 0xC000_00B7;

const SECCOMP_DATA_NR: u32 = 0;
const SECCOMP_DATA_ARCH: u32 = 4;
const SECCOMP_DATA_ARG1: u32 = 24;

const BPF_LD_W_ABS: u16 = 0x20;
const BPF_JMP_JEQ_K: u16 = 0x15;
const BPF_JMP_JA: u16 = 0x05;
const BPF_ALU_AND_K: u16 = 0x54;
const BPF_RET_K: u16 = 0x06;

const IOCTL_MASK: u32 = 0xC000_FFFF;
const IOC_NONE: u32 = 0;
const IOC_WRITE: u32 = 1;
const IOC_READ: u32 = 2;
const EVDEV_TYPE: u32 = b'E' as u32;
const UINPUT_TYPE: u32 = b'U' as u32;

/// Syscalls that turn a limited device compromise into a kernel/process
/// compromise. These stay denied even though the allow-by-default BPF default
/// keeps the rest of the helper runtime compatible.
const DENIED_SYSCALLS: &[libc::c_long] = &[
    libc::SYS_ptrace,
    libc::SYS_process_vm_readv,
    libc::SYS_process_vm_writev,
    libc::SYS_bpf,
    libc::SYS_perf_event_open,
    libc::SYS_userfaultfd,
    libc::SYS_keyctl,
    libc::SYS_add_key,
    libc::SYS_request_key,
    libc::SYS_mount,
    libc::SYS_umount2,
    libc::SYS_pivot_root,
    libc::SYS_chroot,
    libc::SYS_unshare,
    libc::SYS_setns,
    libc::SYS_init_module,
    libc::SYS_finit_module,
    libc::SYS_delete_module,
    libc::SYS_kexec_load,
    libc::SYS_kexec_file_load,
    libc::SYS_open_by_handle_at,
    libc::SYS_name_to_handle_at,
    libc::SYS_io_uring_setup,
    libc::SYS_io_uring_enter,
    libc::SYS_io_uring_register,
    libc::SYS_swapon,
    libc::SYS_swapoff,
    libc::SYS_reboot,
    libc::SYS_acct,
    libc::SYS_quotactl,
    libc::SYS_lookup_dcookie,
    libc::SYS_syslog,
    libc::SYS_kcmp,
    libc::SYS_pidfd_getfd,
    libc::SYS_move_mount,
    libc::SYS_fsopen,
    libc::SYS_fsconfig,
    libc::SYS_fsmount,
    libc::SYS_fspick,
    libc::SYS_open_tree,
    libc::SYS_mount_setattr,
];

const fn ioc(direction: u32, kind: u32, nr: u32) -> u32 {
    (direction << 30) | (kind << 8) | nr
}

/// The exact request table. `_IOC` size bits are deliberately masked out:
/// evdev's `ioctl_read_buf!` derives the size from the caller's buffer, while
/// the kernel dispatches on direction/type/number.
pub(crate) fn allowed_ioctls() -> Vec<u32> {
    let mut requests = Vec::with_capacity(160);
    for nr in 0x01..=0x0a {
        requests.push(ioc(IOC_READ, EVDEV_TYPE, nr));
    }
    for nr in 0x18..=0x1b {
        requests.push(ioc(IOC_READ, EVDEV_TYPE, nr));
    }
    for nr in 0x20..=0x3f {
        requests.push(ioc(IOC_READ, EVDEV_TYPE, nr));
    }
    for nr in 0x40..=0x7f {
        requests.push(ioc(IOC_READ, EVDEV_TYPE, nr));
    }
    requests.push(ioc(IOC_READ, EVDEV_TYPE, 0x84));
    for nr in [0x90, 0x91, 0xa0] {
        requests.push(ioc(IOC_WRITE, EVDEV_TYPE, nr));
    }
    for nr in [1, 2] {
        requests.push(ioc(IOC_NONE, UINPUT_TYPE, nr));
    }
    for nr in [3, 4] {
        requests.push(ioc(IOC_WRITE, UINPUT_TYPE, nr));
    }
    for nr in 100..=110 {
        requests.push(ioc(IOC_WRITE, UINPUT_TYPE, nr));
    }
    requests.push(ioc(IOC_READ, UINPUT_TYPE, 300));
    // mio may set nonblocking on a Unix pipe with FIONBIO rather than fcntl.
    requests.push(libc::FIONBIO as u32);
    requests.sort_unstable();
    requests.dedup();
    requests
}

#[cfg(test)]
pub(crate) fn is_allowed_ioctl(request: u32) -> bool {
    allowed_ioctls()
        .binary_search(&(request & IOCTL_MASK))
        .is_ok()
}

fn stmt(code: u16, k: u32) -> libc::sock_filter {
    libc::sock_filter {
        code,
        jt: 0,
        jf: 0,
        k,
    }
}

fn jump(code: u16, k: u32, jt: u8, jf: u8) -> libc::sock_filter {
    libc::sock_filter { code, jt, jf, k }
}

fn ret(action: u32) -> libc::sock_filter {
    stmt(BPF_RET_K, action)
}

fn deny_errno() -> u32 {
    libc::SECCOMP_RET_ERRNO | (libc::EPERM as u32 & libc::SECCOMP_RET_DATA)
}

/// Build the BPF program. The final `ja` uses a 32-bit jump so the ioctl table
/// can grow without hitting `sock_filter`'s 8-bit conditional jump limit.
pub(crate) fn build_program() -> Vec<libc::sock_filter> {
    let mut program = Vec::with_capacity(2 * DENIED_SYSCALLS.len() + 32);
    program.push(stmt(BPF_LD_W_ABS, SECCOMP_DATA_ARCH));
    program.push(jump(BPF_JMP_JEQ_K, AUDIT_ARCH_NATIVE, 1, 0));
    program.push(ret(libc::SECCOMP_RET_KILL_PROCESS));
    program.push(stmt(BPF_LD_W_ABS, SECCOMP_DATA_NR));
    #[cfg(target_arch = "x86_64")]
    {
        // Reject the x32 ABI so its high-bit syscall numbers cannot bypass
        // the native ioctl table.
        program.push(stmt(BPF_ALU_AND_K, 0x4000_0000));
        program.push(jump(BPF_JMP_JEQ_K, 0, 1, 0));
        program.push(ret(deny_errno()));
        program.push(stmt(BPF_LD_W_ABS, SECCOMP_DATA_NR));
    }
    for syscall in DENIED_SYSCALLS {
        program.push(jump(BPF_JMP_JEQ_K, *syscall as u32, 0, 1));
        program.push(ret(deny_errno()));
    }
    program.push(jump(BPF_JMP_JEQ_K, libc::SYS_ioctl as u32, 0, 1));
    let jump_index = program.len();
    program.push(jump(BPF_JMP_JA, 0, 0, 0));
    program.push(ret(libc::SECCOMP_RET_ALLOW));

    let ioctl_start = program.len();
    program.push(stmt(BPF_LD_W_ABS, SECCOMP_DATA_ARG1));
    program.push(stmt(BPF_ALU_AND_K, IOCTL_MASK));
    for request in allowed_ioctls() {
        program.push(jump(BPF_JMP_JEQ_K, request, 0, 1));
        program.push(ret(libc::SECCOMP_RET_ALLOW));
    }
    program.push(ret(deny_errno()));

    let offset = ioctl_start - (jump_index + 1);
    program[jump_index].k = u32::try_from(offset).expect("ioctl program offset fits u32");
    program
}

/// Install the filter on the calling thread. The helper calls this before
/// creating its runtime, so worker threads inherit the policy.
#[allow(unsafe_code)]
pub(crate) fn install() -> std::io::Result<()> {
    let mut program = build_program();
    let mut fprog = libc::sock_fprog {
        len: u16::try_from(program.len())
            .map_err(|_| std::io::Error::other("seccomp program too large"))?,
        filter: program.as_mut_ptr(),
    };
    // SAFETY: the option values and fprog pointer follow the kernel ABI;
    // `program` and `fprog` outlive both calls.
    let no_new_privs = unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) };
    if no_new_privs != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `PR_SET_SECCOMP` with `SECCOMP_MODE_FILTER` reads the validated
    // `sock_fprog` for the duration of the call; the filter is copied by the
    // kernel before returning.
    let installed = unsafe {
        libc::prctl(
            libc::PR_SET_SECCOMP,
            libc::SECCOMP_MODE_FILTER as libc::c_ulong,
            &mut fprog as *mut libc::sock_fprog,
        )
    };
    if installed != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_covers_input_and_uinput_requests_without_keymap_writes() {
        assert!(is_allowed_ioctl(ioc(IOC_READ, EVDEV_TYPE, 0x01)));
        assert!(is_allowed_ioctl(
            ioc(IOC_READ, EVDEV_TYPE, 0x06) | 256 << 16
        ));
        assert!(
            is_allowed_ioctl(ioc(IOC_READ, EVDEV_TYPE, 0x20)),
            "EVIOCGPROP must stay allowed for touchpad property checks"
        );
        assert!(is_allowed_ioctl(ioc(IOC_READ, EVDEV_TYPE, 0x40),));
        assert!(is_allowed_ioctl(ioc(IOC_READ, EVDEV_TYPE, 0x40 + 0x3f)));
        assert!(is_allowed_ioctl(ioc(IOC_WRITE, EVDEV_TYPE, 0x90)));
        assert!(is_allowed_ioctl(ioc(IOC_NONE, UINPUT_TYPE, 1)));
        assert!(is_allowed_ioctl(ioc(IOC_WRITE, UINPUT_TYPE, 108)));
        assert!(is_allowed_ioctl(libc::FIONBIO as u32));
        assert!(!is_allowed_ioctl(ioc(IOC_WRITE, EVDEV_TYPE, 0x04)));
        assert!(!is_allowed_ioctl(ioc(IOC_READ, EVDEV_TYPE, 0x80)));
        assert!(!is_allowed_ioctl(ioc(IOC_WRITE, UINPUT_TYPE, 200)));
        assert!(!is_allowed_ioctl(0xdead_beef));
    }

    #[test]
    fn program_kills_foreign_architectures_and_denies_post_exploitation_syscalls() {
        let program = build_program();
        assert_eq!(program[0].k, SECCOMP_DATA_ARCH);
        assert_eq!(program[1].k, AUDIT_ARCH_NATIVE);
        assert_eq!(program[2].k, libc::SECCOMP_RET_KILL_PROCESS);
        assert!(
            program
                .iter()
                .any(|instruction| instruction.code == BPF_JMP_JEQ_K
                    && instruction.k == libc::SYS_ptrace as u32)
        );
        assert!(
            program
                .iter()
                .filter(|instruction| instruction.code == BPF_RET_K)
                .any(|instruction| instruction.k == deny_errno())
        );
        assert!(
            program
                .iter()
                .any(|instruction| instruction.k == IOCTL_MASK)
        );
        #[cfg(target_arch = "x86_64")]
        assert!(
            program.iter().any(
                |instruction| instruction.code == BPF_ALU_AND_K && instruction.k == 0x4000_0000
            )
        );
    }

    #[test]
    #[allow(unsafe_code)]
    fn unknown_ioctl_is_denied_by_the_installed_kernel_filter() {
        std::thread::spawn(|| {
            if let Err(err) = install() {
                let code = err.raw_os_error();
                if code == Some(libc::ENOSYS) || code == Some(libc::EINVAL) {
                    return;
                }
                panic!("install seccomp: {err}");
            }
            // SAFETY: fd -1 is intentionally invalid; the filter decision is
            // observed before the kernel reaches descriptor validation.
            let allowed = unsafe { libc::ioctl(-1, u64::from(ioc(IOC_READ, EVDEV_TYPE, 0x06)), 0) };
            let allowed_error = std::io::Error::last_os_error().raw_os_error();
            assert_eq!(allowed, -1);
            assert_eq!(allowed_error, Some(libc::EBADF));

            // SAFETY: same invalid fd; this request must be rejected by seccomp.
            let denied = unsafe { libc::ioctl(-1, u64::from(ioc(IOC_WRITE, EVDEV_TYPE, 0x80)), 0) };
            let denied_error = std::io::Error::last_os_error().raw_os_error();
            assert_eq!(denied, -1);
            assert_eq!(denied_error, Some(libc::EPERM));

            // SAFETY: the syscall is expected to fail with EPERM before any
            // process state is touched.
            let ptrace = unsafe { libc::syscall(libc::SYS_ptrace, libc::PTRACE_TRACEME, 0, 0, 0) };
            assert_eq!(ptrace, -1);
            assert_eq!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(libc::EPERM)
            );
            // SAFETY: getpid has no arguments or side effects.
            assert!(unsafe { libc::syscall(libc::SYS_getpid) } > 0);
        })
        .join()
        .expect("seccomp worker thread");
    }
}
