//! What macOS says of the machine and of this process: memory, processors, how long it has been
//! up; and its own numbers for signals and errors, which are not Linux's.

use std::ffi::{CStr, c_void};

/// Node's signals, with macOS's numbers.
pub(crate) const SIGNALS: &[(&str, i64)] = &[
    ("SIGHUP", libc::SIGHUP as i64),
    ("SIGINT", libc::SIGINT as i64),
    ("SIGQUIT", libc::SIGQUIT as i64),
    ("SIGILL", libc::SIGILL as i64),
    ("SIGTRAP", libc::SIGTRAP as i64),
    ("SIGABRT", libc::SIGABRT as i64),
    ("SIGIOT", libc::SIGABRT as i64),
    ("SIGBUS", libc::SIGBUS as i64),
    ("SIGFPE", libc::SIGFPE as i64),
    ("SIGKILL", libc::SIGKILL as i64),
    ("SIGUSR1", libc::SIGUSR1 as i64),
    ("SIGSEGV", libc::SIGSEGV as i64),
    ("SIGUSR2", libc::SIGUSR2 as i64),
    ("SIGPIPE", libc::SIGPIPE as i64),
    ("SIGALRM", libc::SIGALRM as i64),
    ("SIGTERM", libc::SIGTERM as i64),
    ("SIGCHLD", libc::SIGCHLD as i64),
    ("SIGCONT", libc::SIGCONT as i64),
    ("SIGSTOP", libc::SIGSTOP as i64),
    ("SIGTSTP", libc::SIGTSTP as i64),
    ("SIGTTIN", libc::SIGTTIN as i64),
    ("SIGTTOU", libc::SIGTTOU as i64),
    ("SIGURG", libc::SIGURG as i64),
    ("SIGXCPU", libc::SIGXCPU as i64),
    ("SIGXFSZ", libc::SIGXFSZ as i64),
    ("SIGVTALRM", libc::SIGVTALRM as i64),
    ("SIGPROF", libc::SIGPROF as i64),
    ("SIGWINCH", libc::SIGWINCH as i64),
    ("SIGIO", libc::SIGIO as i64),
    ("SIGINFO", libc::SIGINFO as i64),
    ("SIGSYS", libc::SIGSYS as i64),
];

/// Error numbers, macOS's.
pub(crate) const ERRNO: &[(&str, i64)] = &[
    ("E2BIG", libc::E2BIG as i64),
    ("EACCES", libc::EACCES as i64),
    ("EADDRINUSE", libc::EADDRINUSE as i64),
    ("EADDRNOTAVAIL", libc::EADDRNOTAVAIL as i64),
    ("EAFNOSUPPORT", libc::EAFNOSUPPORT as i64),
    ("EAGAIN", libc::EAGAIN as i64),
    ("EALREADY", libc::EALREADY as i64),
    ("EBADF", libc::EBADF as i64),
    ("EBADMSG", libc::EBADMSG as i64),
    ("EBUSY", libc::EBUSY as i64),
    ("ECANCELED", libc::ECANCELED as i64),
    ("ECHILD", libc::ECHILD as i64),
    ("ECONNABORTED", libc::ECONNABORTED as i64),
    ("ECONNREFUSED", libc::ECONNREFUSED as i64),
    ("ECONNRESET", libc::ECONNRESET as i64),
    ("EDEADLK", libc::EDEADLK as i64),
    ("EDESTADDRREQ", libc::EDESTADDRREQ as i64),
    ("EDOM", libc::EDOM as i64),
    ("EDQUOT", libc::EDQUOT as i64),
    ("EEXIST", libc::EEXIST as i64),
    ("EFAULT", libc::EFAULT as i64),
    ("EFBIG", libc::EFBIG as i64),
    ("EHOSTUNREACH", libc::EHOSTUNREACH as i64),
    ("EIDRM", libc::EIDRM as i64),
    ("EILSEQ", libc::EILSEQ as i64),
    ("EINPROGRESS", libc::EINPROGRESS as i64),
    ("EINTR", libc::EINTR as i64),
    ("EINVAL", libc::EINVAL as i64),
    ("EIO", libc::EIO as i64),
    ("EISCONN", libc::EISCONN as i64),
    ("EISDIR", libc::EISDIR as i64),
    ("ELOOP", libc::ELOOP as i64),
    ("EMFILE", libc::EMFILE as i64),
    ("EMLINK", libc::EMLINK as i64),
    ("EMSGSIZE", libc::EMSGSIZE as i64),
    ("EMULTIHOP", libc::EMULTIHOP as i64),
    ("ENAMETOOLONG", libc::ENAMETOOLONG as i64),
    ("ENETDOWN", libc::ENETDOWN as i64),
    ("ENETRESET", libc::ENETRESET as i64),
    ("ENETUNREACH", libc::ENETUNREACH as i64),
    ("ENFILE", libc::ENFILE as i64),
    ("ENOBUFS", libc::ENOBUFS as i64),
    ("ENODATA", libc::ENODATA as i64),
    ("ENODEV", libc::ENODEV as i64),
    ("ENOENT", libc::ENOENT as i64),
    ("ENOEXEC", libc::ENOEXEC as i64),
    ("ENOLCK", libc::ENOLCK as i64),
    ("ENOLINK", libc::ENOLINK as i64),
    ("ENOMEM", libc::ENOMEM as i64),
    ("ENOMSG", libc::ENOMSG as i64),
    ("ENOPROTOOPT", libc::ENOPROTOOPT as i64),
    ("ENOSPC", libc::ENOSPC as i64),
    ("ENOSR", libc::ENOSR as i64),
    ("ENOSTR", libc::ENOSTR as i64),
    ("ENOSYS", libc::ENOSYS as i64),
    ("ENOTCONN", libc::ENOTCONN as i64),
    ("ENOTDIR", libc::ENOTDIR as i64),
    ("ENOTEMPTY", libc::ENOTEMPTY as i64),
    ("ENOTSOCK", libc::ENOTSOCK as i64),
    ("ENOTSUP", libc::ENOTSUP as i64),
    ("ENOTTY", libc::ENOTTY as i64),
    ("ENXIO", libc::ENXIO as i64),
    ("EOPNOTSUPP", libc::EOPNOTSUPP as i64),
    ("EOVERFLOW", libc::EOVERFLOW as i64),
    ("EPERM", libc::EPERM as i64),
    ("EPIPE", libc::EPIPE as i64),
    ("EPROTO", libc::EPROTO as i64),
    ("EPROTONOSUPPORT", libc::EPROTONOSUPPORT as i64),
    ("EPROTOTYPE", libc::EPROTOTYPE as i64),
    ("ERANGE", libc::ERANGE as i64),
    ("EROFS", libc::EROFS as i64),
    ("ESPIPE", libc::ESPIPE as i64),
    ("ESRCH", libc::ESRCH as i64),
    ("ESTALE", libc::ESTALE as i64),
    ("ETIME", libc::ETIME as i64),
    ("ETIMEDOUT", libc::ETIMEDOUT as i64),
    ("ETXTBSY", libc::ETXTBSY as i64),
    ("EWOULDBLOCK", libc::EWOULDBLOCK as i64),
    ("EXDEV", libc::EXDEV as i64),
];

/// The number the system keeps under `name`.
fn number<T: Copy + Default>(name: &CStr) -> Option<T> {
    let mut value = T::default();
    let mut size = size_of::<T>();
    let into = (&raw mut value).cast::<c_void>();
    // SAFETY: the call writes at most `size` bytes, which `value` has.
    let asked =
        unsafe { libc::sysctlbyname(name.as_ptr(), into, &mut size, std::ptr::null_mut(), 0) };
    (asked == 0 && size == size_of::<T>()).then_some(value)
}

/// The machine's memory, in bytes.
pub fn total_memory() -> Option<u64> {
    number(c"hw.memsize")
}

/// The memory no program holds and the system could hand out at once, in bytes: what
/// `os.freemem()` answers.
pub fn free_memory() -> Option<u64> {
    // SAFETY: an all-zero value is valid for the call to fill.
    let mut pages: libc::vm_statistics64 = unsafe { std::mem::zeroed() };
    let mut size = libc::HOST_VM_INFO64_COUNT;
    #[expect(deprecated, reason = "the replacement is a crate of its own")]
    // SAFETY: `size` says how much of `pages` the call may fill.
    let asked = unsafe {
        libc::host_statistics64(
            libc::mach_host_self(),
            libc::HOST_VM_INFO64,
            (&raw mut pages).cast(),
            &mut size,
        )
    };
    // SAFETY: the call takes a constant.
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as u64;
    (asked == 0).then(|| u64::from(pages.free_count) * page)
}

/// What this process holds of memory, in bytes.
#[derive(Clone, Copy, Debug, Default)]
pub struct Footprint {
    /// Everything of it that is in memory, what it shares with others too.
    pub resident: u64,
    /// What is its alone, compressed and swapped pages too: Activity Monitor's "Memory".
    pub private: u64,
    /// The most it was ever charged with.
    pub peak: u64,
}

pub fn footprint() -> Footprint {
    // SAFETY: an all-zero value is valid for the call to fill.
    let mut usage: libc::rusage_info_v4 = unsafe { std::mem::zeroed() };
    // SAFETY: the flavour is the struct's, and the process is this one.
    let asked = unsafe {
        libc::proc_pid_rusage(
            libc::getpid(),
            libc::RUSAGE_INFO_V4,
            (&raw mut usage).cast(),
        )
    };
    if asked != 0 {
        return Footprint::default();
    }
    Footprint {
        resident: usage.ri_resident_size,
        private: usage.ri_phys_footprint,
        peak: usage.ri_lifetime_max_phys_footprint,
    }
}

/// The seconds of processor time this process has used, on all its threads.
pub fn cpu_seconds() -> f64 {
    // SAFETY: an all-zero value is valid for the call to fill.
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    // SAFETY: `usage` is the struct the call fills.
    if unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) } != 0 {
        return 0.;
    }
    let seconds = |time: libc::timeval| time.tv_sec as f64 + f64::from(time.tv_usec) / 1e6;
    seconds(usage.ru_utime) + seconds(usage.ru_stime)
}

/// The seconds since the machine started.
pub(super) fn uptime() -> Option<f64> {
    let mut boot = libc::timeval {
        tv_sec: 0,
        tv_usec: 0,
    };
    let mut size = size_of::<libc::timeval>();
    // SAFETY: the call writes at most `size` bytes, which `boot` has.
    let asked = unsafe {
        libc::sysctlbyname(
            c"kern.boottime".as_ptr(),
            (&raw mut boot).cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?;
    (asked == 0).then(|| (now.as_secs_f64() - boot.tv_sec as f64).max(0.))
}

/// What the processor calls itself.
pub(super) fn processor() -> Option<String> {
    let mut name = [0u8; 128];
    let mut size = name.len();
    // SAFETY: the call writes at most `size` bytes, which `name` has.
    let asked = unsafe {
        libc::sysctlbyname(
            c"machdep.cpu.brand_string".as_ptr(),
            name.as_mut_ptr().cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    let text = CStr::from_bytes_until_nul(&name).ok()?;
    (asked == 0).then(|| text.to_string_lossy().into_owned())
}

/// The milliseconds each processor spent on users' programs, on those of low priority, on the
/// system, and on nothing.
pub(super) fn processor_times() -> Vec<[f64; 4]> {
    let (mut count, mut info, mut size) = (0, std::ptr::null_mut(), 0);
    #[expect(deprecated, reason = "the replacement is a crate of its own")]
    // SAFETY: the call writes how many processors there are and an array of their counters, which
    // is given back below once copied.
    unsafe {
        let asked = libc::host_processor_info(
            libc::mach_host_self(),
            libc::PROCESSOR_CPU_LOAD_INFO,
            &mut count,
            &mut info,
            &mut size,
        );
        if asked != 0 || info.is_null() {
            return Vec::new();
        }
        let loads = std::slice::from_raw_parts(
            info.cast::<libc::processor_cpu_load_info>(),
            count as usize,
        );
        let tick = 1000. / libc::sysconf(libc::_SC_CLK_TCK) as f64;
        let times = loads.iter().map(|load| {
            let of = |state: libc::c_int| f64::from(load.cpu_ticks[state as usize]) * tick;
            [
                of(libc::CPU_STATE_USER),
                of(libc::CPU_STATE_NICE),
                of(libc::CPU_STATE_SYSTEM),
                of(libc::CPU_STATE_IDLE),
            ]
        });
        let times = times.collect();
        libc::vm_deallocate(
            libc::mach_task_self(),
            info as libc::vm_address_t,
            size as usize * size_of::<libc::integer_t>(),
        );
        times
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_machine_says_what_it_has() {
        let (total, free) = (
            total_memory().expect("a size"),
            free_memory().expect("a size"),
        );
        assert!(total >= 1 << 30 && free > 0 && free < total);
        assert!(uptime().expect("a boot time") > 0.);
        assert!(!processor().expect("a name").is_empty());
        let times = processor_times();
        assert_eq!(
            times.len(),
            number::<i32>(c"hw.logicalcpu").expect("a count") as usize
        );
        assert!(times.iter().all(|times| times[3] > 0.));
    }

    #[test]
    fn this_process_is_measured() {
        let held = footprint();
        assert!(held.resident > 0 && held.private > 0 && held.peak >= held.private / 2);
        let before = cpu_seconds();
        let spent = std::time::Instant::now();
        while spent.elapsed().as_millis() < 30 {
            std::hint::black_box(());
        }
        assert!(cpu_seconds() > before);
    }
}
