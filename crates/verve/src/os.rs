//! `os`, and the constants Node keeps for the system: `os.constants` (signals, error numbers,
//! priorities), `fs.constants`, and the old `constants` module that merges them.
//!
//! What the standard library can say is real — the platform, the architecture, the folders, how many
//! processors — and so is what Unix's C library can: the kernel's version, the load, the network.
//! Memory and the time since the start are read from `/proc` on Linux and asked of macOS. What is
//! left, and all of it on Windows, is a plausible figure: enough for code that logs it or sizes a
//! cache by it.

use boa_engine::{
    Context, JsResult, JsString, JsValue, js_string, native_function::NativeFunctionPointer,
};

use crate::native::{arg, array, exports, js_text, object};

#[cfg(target_os = "macos")]
pub mod mac;
#[cfg(unix)]
pub(crate) mod unix;
#[cfg(target_os = "macos")]
pub(crate) use mac::{ERRNO, SIGNALS};

/// `fs.constants`, with Linux's numbers (what Node's own constants are on most systems): code
/// passes them back to `fs`, which reads them with the same numbers.
pub(crate) const FS_CONSTANTS: &[(&str, i64)] = &[
    ("UV_FS_SYMLINK_DIR", 1),
    ("UV_FS_SYMLINK_JUNCTION", 2),
    ("O_RDONLY", 0),
    ("O_WRONLY", 1),
    ("O_RDWR", 2),
    ("UV_DIRENT_UNKNOWN", 0),
    ("UV_DIRENT_FILE", 1),
    ("UV_DIRENT_DIR", 2),
    ("UV_DIRENT_LINK", 3),
    ("UV_DIRENT_FIFO", 4),
    ("UV_DIRENT_SOCKET", 5),
    ("UV_DIRENT_CHAR", 6),
    ("UV_DIRENT_BLOCK", 7),
    ("S_IFMT", 0o170000),
    ("S_IFREG", 0o100000),
    ("S_IFDIR", 0o040000),
    ("S_IFCHR", 0o020000),
    ("S_IFBLK", 0o060000),
    ("S_IFIFO", 0o010000),
    ("S_IFLNK", 0o120000),
    ("S_IFSOCK", 0o140000),
    ("O_CREAT", 0o100),
    ("O_EXCL", 0o200),
    ("UV_FS_O_FILEMAP", 0),
    ("O_NOCTTY", 0o400),
    ("O_TRUNC", 0o1000),
    ("O_APPEND", 0o2000),
    ("O_DIRECTORY", 0o200000),
    ("O_NOATIME", 0o1000000),
    ("O_NOFOLLOW", 0o400000),
    ("O_SYNC", 0o4010000),
    ("O_DSYNC", 0o10000),
    ("O_DIRECT", 0o40000),
    ("O_NONBLOCK", 0o4000),
    ("S_IRWXU", 0o700),
    ("S_IRUSR", 0o400),
    ("S_IWUSR", 0o200),
    ("S_IXUSR", 0o100),
    ("S_IRWXG", 0o70),
    ("S_IRGRP", 0o40),
    ("S_IWGRP", 0o20),
    ("S_IXGRP", 0o10),
    ("S_IRWXO", 0o7),
    ("S_IROTH", 0o4),
    ("S_IWOTH", 0o2),
    ("S_IXOTH", 0o1),
    ("F_OK", 0),
    ("R_OK", 4),
    ("W_OK", 2),
    ("X_OK", 1),
    ("UV_FS_COPYFILE_EXCL", 1),
    ("COPYFILE_EXCL", 1),
    ("UV_FS_COPYFILE_FICLONE", 2),
    ("COPYFILE_FICLONE", 2),
    ("UV_FS_COPYFILE_FICLONE_FORCE", 4),
    ("COPYFILE_FICLONE_FORCE", 4),
];

#[cfg(not(target_os = "macos"))]
pub(crate) const SIGNALS: &[(&str, i64)] = &[
    ("SIGHUP", 1),
    ("SIGINT", 2),
    ("SIGQUIT", 3),
    ("SIGILL", 4),
    ("SIGTRAP", 5),
    ("SIGABRT", 6),
    ("SIGIOT", 6),
    ("SIGBUS", 7),
    ("SIGFPE", 8),
    ("SIGKILL", 9),
    ("SIGUSR1", 10),
    ("SIGSEGV", 11),
    ("SIGUSR2", 12),
    ("SIGPIPE", 13),
    ("SIGALRM", 14),
    ("SIGTERM", 15),
    ("SIGCHLD", 17),
    ("SIGSTKFLT", 16),
    ("SIGCONT", 18),
    ("SIGSTOP", 19),
    ("SIGTSTP", 20),
    ("SIGTTIN", 21),
    ("SIGTTOU", 22),
    ("SIGURG", 23),
    ("SIGXCPU", 24),
    ("SIGXFSZ", 25),
    ("SIGVTALRM", 26),
    ("SIGPROF", 27),
    ("SIGWINCH", 28),
    ("SIGIO", 29),
    ("SIGPOLL", 29),
    ("SIGPWR", 30),
    ("SIGSYS", 31),
];

/// Error numbers, Linux's; `fs` errors carry them negated as `errno`, as libuv's do.
#[cfg(not(target_os = "macos"))]
pub(crate) const ERRNO: &[(&str, i64)] = &[
    ("E2BIG", 7),
    ("EACCES", 13),
    ("EADDRINUSE", 98),
    ("EADDRNOTAVAIL", 99),
    ("EAFNOSUPPORT", 97),
    ("EAGAIN", 11),
    ("EALREADY", 114),
    ("EBADF", 9),
    ("EBADMSG", 74),
    ("EBUSY", 16),
    ("ECANCELED", 125),
    ("ECHILD", 10),
    ("ECONNABORTED", 103),
    ("ECONNREFUSED", 111),
    ("ECONNRESET", 104),
    ("EDEADLK", 35),
    ("EDESTADDRREQ", 89),
    ("EDOM", 33),
    ("EDQUOT", 122),
    ("EEXIST", 17),
    ("EFAULT", 14),
    ("EFBIG", 27),
    ("EHOSTUNREACH", 113),
    ("EIDRM", 43),
    ("EILSEQ", 84),
    ("EINPROGRESS", 115),
    ("EINTR", 4),
    ("EINVAL", 22),
    ("EIO", 5),
    ("EISCONN", 106),
    ("EISDIR", 21),
    ("ELOOP", 40),
    ("EMFILE", 24),
    ("EMLINK", 31),
    ("EMSGSIZE", 90),
    ("EMULTIHOP", 72),
    ("ENAMETOOLONG", 36),
    ("ENETDOWN", 100),
    ("ENETRESET", 102),
    ("ENETUNREACH", 101),
    ("ENFILE", 23),
    ("ENOBUFS", 105),
    ("ENODATA", 61),
    ("ENODEV", 19),
    ("ENOENT", 2),
    ("ENOEXEC", 8),
    ("ENOLCK", 37),
    ("ENOLINK", 67),
    ("ENOMEM", 12),
    ("ENOMSG", 42),
    ("ENOPROTOOPT", 92),
    ("ENOSPC", 28),
    ("ENOSR", 63),
    ("ENOSTR", 60),
    ("ENOSYS", 38),
    ("ENOTCONN", 107),
    ("ENOTDIR", 20),
    ("ENOTEMPTY", 39),
    ("ENOTSOCK", 88),
    ("ENOTSUP", 95),
    ("ENOTTY", 25),
    ("ENXIO", 6),
    ("EOPNOTSUPP", 95),
    ("EOVERFLOW", 75),
    ("EPERM", 1),
    ("EPIPE", 32),
    ("EPROTO", 71),
    ("EPROTONOSUPPORT", 93),
    ("EPROTOTYPE", 91),
    ("ERANGE", 34),
    ("EROFS", 30),
    ("ESPIPE", 29),
    ("ESRCH", 3),
    ("ESTALE", 116),
    ("ETIME", 62),
    ("ETIMEDOUT", 110),
    ("ETXTBSY", 26),
    ("EWOULDBLOCK", 11),
    ("EXDEV", 18),
];

const PRIORITY: &[(&str, i64)] = &[
    ("PRIORITY_LOW", 19),
    ("PRIORITY_BELOW_NORMAL", 10),
    ("PRIORITY_NORMAL", 0),
    ("PRIORITY_ABOVE_NORMAL", -7),
    ("PRIORITY_HIGH", -14),
    ("PRIORITY_HIGHEST", -20),
];

/// The name of a system error. `None` where [`ERRNO`] does not have the system's own numbers.
pub(crate) fn errno_name(error: &std::io::Error) -> Option<&'static str> {
    if !cfg!(any(target_os = "linux", target_os = "macos")) {
        return None;
    }
    let number = i64::from(error.raw_os_error()?);
    ERRNO
        .iter()
        .find(|(_, known)| *known == number)
        .map(|(name, _)| *name)
}

/// The error number of `code`, as `os.constants.errno` has it.
pub(crate) fn errno(code: &str) -> i64 {
    ERRNO
        .iter()
        .find(|(name, _)| *name == code)
        .map_or(0, |(_, n)| *n)
}

pub(crate) fn constants_object(
    context: &mut Context,
    list: &[(&str, i64)],
) -> JsResult<boa_engine::JsObject> {
    let out = object(context);
    for (name, value) in list {
        out.set(JsString::from(*name), *value as f64, false, context)?;
    }
    Ok(out)
}

fn home() -> String {
    std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .unwrap_or_else(|_| "/".into())
}

fn user() -> String {
    std::env::var("USERNAME")
        .or_else(|_| std::env::var("USER"))
        .unwrap_or_default()
}

pub(crate) fn cores() -> usize {
    std::thread::available_parallelism().map_or(1, |n| n.get())
}

/// A line of `/proc/meminfo`, in bytes.
#[cfg(not(target_os = "macos"))]
fn meminfo(key: &str) -> Option<f64> {
    let text = std::fs::read_to_string("/proc/meminfo").ok()?;
    let line = text.lines().find(|l| l.starts_with(key))?;
    let kb: f64 = line.split_whitespace().nth(1)?.parse().ok()?;
    Some(kb * 1024.)
}

/// The machine's memory and what is free of it, in bytes.
fn memory() -> (f64, f64) {
    const GIB: f64 = 1024. * 1024. * 1024.;
    #[cfg(target_os = "macos")]
    let (total, free) = {
        let bytes = |size: Option<u64>| size.map(|size| size as f64);
        (bytes(mac::total_memory()), bytes(mac::free_memory()))
    };
    #[cfg(not(target_os = "macos"))]
    let (total, free) = (meminfo("MemTotal:"), meminfo("MemAvailable:"));
    (total.unwrap_or(16. * GIB), free.unwrap_or(8. * GIB))
}

/// The seconds since the machine started, where the system says.
fn uptime() -> Option<f64> {
    #[cfg(target_os = "macos")]
    return mac::uptime();
    #[cfg(not(target_os = "macos"))]
    {
        let text = std::fs::read_to_string("/proc/uptime").ok()?;
        text.split_whitespace().next()?.parse().ok()
    }
}

/// Each processor's name and the milliseconds it spent as `os.cpus()` lists them: `user`, `nice`,
/// `sys` and `idle`.
pub(crate) fn processors() -> Vec<(String, [f64; 4])> {
    #[cfg(target_os = "macos")]
    {
        let name = mac::processor().unwrap_or_else(|| "CPU".into());
        let times = mac::processor_times();
        if !times.is_empty() {
            return times.into_iter().map(|t| (name.clone(), t)).collect();
        }
    }
    vec![("CPU".into(), [0.; 4]); cores()]
}

/// `os.networkInterfaces()`: the addresses of each interface that is up.
#[cfg(unix)]
fn network_interfaces(context: &mut Context) -> JsResult<JsValue> {
    let out = object(context);
    let addresses = unix::addresses();
    let mut names: Vec<&str> = Vec::new();
    for address in &addresses {
        if !names.contains(&address.interface.as_str()) {
            names.push(&address.interface);
        }
    }
    for name in names {
        let mut list = Vec::new();
        for of in addresses.iter().filter(|a| a.interface == name) {
            let entry = object(context);
            let mac = of.mac.map(|byte| format!("{byte:02x}")).join(":");
            let v6 = of.address.is_ipv6();
            let cidr = format!("{}/{}", of.address, of.prefix());
            for (key, value) in [
                ("address", js_text(&of.address.to_string())),
                ("netmask", js_text(&of.netmask.to_string())),
                ("family", js_text(if v6 { "IPv6" } else { "IPv4" })),
                ("mac", js_text(&mac)),
                ("internal", of.internal.into()),
                ("cidr", js_text(&cidr)),
            ] {
                entry.set(JsString::from(key), value, false, context)?;
            }
            if v6 {
                entry.set(js_string!("scopeid"), of.scope, false, context)?;
            }
            list.push(entry.into());
        }
        let list = array(context, list);
        out.set(JsString::from(name), list, false, context)?;
    }
    Ok(out.into())
}

#[cfg(not(unix))]
fn network_interfaces(context: &mut Context) -> JsResult<JsValue> {
    Ok(object(context).into())
}

pub(crate) fn release() -> String {
    #[cfg(unix)]
    if let Some((release, _)) = unix::kernel() {
        return release;
    }
    match std::env::consts::OS {
        "windows" => "10.0.19045".into(),
        "macos" => "24.0.0".into(),
        _ => "6.0.0".into(),
    }
}

pub(crate) fn os_type() -> &'static str {
    match std::env::consts::OS {
        "windows" => "Windows_NT",
        "macos" | "ios" => "Darwin",
        "freebsd" => "FreeBSD",
        "openbsd" => "OpenBSD",
        _ => "Linux",
    }
}

pub(crate) fn machine() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "x86_64",
        "aarch64" => {
            if cfg!(target_os = "linux") {
                "aarch64"
            } else {
                "arm64"
            }
        }
        "x86" => "i686",
        other => other,
    }
}

pub(crate) fn arch_name() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        "x86" => "ia32",
        other => other,
    }
}

pub(crate) fn os_version() -> String {
    #[cfg(unix)]
    if let Some((_, version)) = unix::kernel() {
        return version;
    }
    match std::env::consts::OS {
        "windows" => "Windows 10 Pro".into(),
        "macos" => "Darwin Kernel Version 24.0.0".into(),
        _ => "#1 SMP".into(),
    }
}

pub(crate) fn hostname() -> String {
    #[cfg(unix)]
    if let Some(name) = unix::hostname() {
        return name;
    }
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .ok()
        .or_else(|| {
            std::fs::read_to_string("/etc/hostname")
                .ok()
                .map(|t| t.trim().to_owned())
        })
        .unwrap_or_else(|| "localhost".into())
}

const OS_FUNCTIONS: &[(&str, usize, NativeFunctionPointer)] = &[
    ("platform", 0, |_, _, _| {
        Ok(js_text(crate::node::platform()))
    }),
    ("type", 0, |_, _, _| Ok(js_text(os_type()))),
    ("arch", 0, |_, _, _| Ok(js_text(arch_name()))),
    ("machine", 0, |_, _, _| Ok(js_text(machine()))),
    ("release", 0, |_, _, _| Ok(js_text(&release()))),
    ("version", 0, |_, _, _| Ok(js_text(&os_version()))),
    ("homedir", 0, |_, _, _| Ok(js_text(&home()))),
    ("tmpdir", 0, |_, _, _| {
        let dir = std::env::temp_dir().to_string_lossy().into_owned();
        // Node takes off a trailing separator (but not a root's).
        let trimmed = dir.trim_end_matches(['/', '\\']);
        Ok(js_text(if trimmed.is_empty() || trimmed.ends_with(':') {
            &dir
        } else {
            trimmed
        }))
    }),
    ("hostname", 0, |_, _, _| Ok(js_text(&hostname()))),
    ("cpus", 0, |_, _, cx| {
        let mut list = Vec::new();
        for (model, [user, nice, sys, idle]) in processors() {
            let cpu = object(cx);
            cpu.set(js_string!("model"), js_text(&model), false, cx)?;
            cpu.set(js_string!("speed"), 2400, false, cx)?;
            let times = object(cx);
            let spent = [
                ("user", user),
                ("nice", nice),
                ("sys", sys),
                ("idle", idle),
                ("irq", 0.),
            ];
            for (key, time) in spent {
                times.set(JsString::from(key), time.floor(), false, cx)?;
            }
            cpu.set(js_string!("times"), times, false, cx)?;
            list.push(cpu.into());
        }
        Ok(array(cx, list))
    }),
    ("availableParallelism", 0, |_, _, _| Ok(cores().into())),
    ("totalmem", 0, |_, _, _| Ok(memory().0.into())),
    ("freemem", 0, |_, _, _| Ok(memory().1.into())),
    ("uptime", 0, |_, _, cx| {
        Ok(uptime()
            .unwrap_or_else(|| 3600. + crate::now(cx) / 1000.)
            .floor()
            .into())
    }),
    ("loadavg", 0, |_, _, cx| {
        // Windows has none, and Node says three zeros there.
        #[cfg(unix)]
        let load = unix::load();
        #[cfg(not(unix))]
        let load = [0.; 3];
        Ok(array(cx, load.map(JsValue::from).to_vec()))
    }),
    ("networkInterfaces", 0, |_, _, cx| network_interfaces(cx)),
    ("endianness", 0, |_, _, _| {
        Ok(js_text(if cfg!(target_endian = "little") {
            "LE"
        } else {
            "BE"
        }))
    }),
    ("getPriority", 1, |_, _, _| Ok(0.into())),
    ("setPriority", 2, |_, _, _| Ok(JsValue::undefined())),
    ("userInfo", 1, |_, args, cx| {
        let info = object(cx);
        let as_buffer = crate::native::get(&arg(args, 0), "encoding", cx)?
            .as_string()
            .is_some_and(|e| e.to_std_string_escaped() == "buffer");
        let text = |value: &str, cx: &mut Context| -> JsResult<JsValue> {
            if as_buffer {
                crate::encoding::make_buffer(cx, value.as_bytes().to_vec())
            } else {
                Ok(js_text(value))
            }
        };
        #[cfg(unix)]
        let [user_id, _, group_id, _] = unix::ids();
        #[cfg(not(unix))]
        let (user_id, group_id) = (-1, -1);
        info.set(js_string!("uid"), user_id, false, cx)?;
        info.set(js_string!("gid"), group_id, false, cx)?;
        let username = text(&user(), cx)?;
        info.set(js_string!("username"), username, false, cx)?;
        let homedir = text(&home(), cx)?;
        info.set(js_string!("homedir"), homedir, false, cx)?;
        let shell = if cfg!(windows) {
            JsValue::null()
        } else {
            text(
                &std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".into()),
                cx,
            )?
        };
        info.set(js_string!("shell"), shell, false, cx)?;
        Ok(info.into())
    }),
];

pub(crate) fn module(context: &mut Context, _: &str) -> JsResult<JsValue> {
    let os = object(context);
    exports(context, &os, OS_FUNCTIONS)?;
    os.set(
        js_string!("EOL"),
        js_text(if cfg!(windows) { "\r\n" } else { "\n" }),
        false,
        context,
    )?;
    os.set(
        js_string!("devNull"),
        js_text(if cfg!(windows) {
            "\\\\.\\nul"
        } else {
            "/dev/null"
        }),
        false,
        context,
    )?;
    let constants = object(context);
    let signals = constants_object(context, SIGNALS)?;
    constants.set(js_string!("signals"), signals, false, context)?;
    let errno = constants_object(context, ERRNO)?;
    constants.set(js_string!("errno"), errno, false, context)?;
    let priority = constants_object(context, PRIORITY)?;
    constants.set(js_string!("priority"), priority, false, context)?;
    let dlopen = constants_object(
        context,
        &[
            ("RTLD_LAZY", 1),
            ("RTLD_NOW", 2),
            (
                "RTLD_GLOBAL",
                if cfg!(target_os = "macos") { 8 } else { 256 },
            ),
            ("RTLD_LOCAL", if cfg!(target_os = "macos") { 4 } else { 0 }),
        ],
    )?;
    constants.set(js_string!("dlopen"), dlopen, false, context)?;
    constants.set(js_string!("UV_UDP_REUSEADDR"), 4, false, context)?;
    os.set(js_string!("constants"), constants, false, context)?;
    Ok(os.into())
}

/// The deprecated `constants` module: `os.constants`' error numbers, signals and priorities and
/// `fs.constants`, all at the top level.
pub(crate) fn constants_module(context: &mut Context, _: &str) -> JsResult<JsValue> {
    let out = object(context);
    for list in [ERRNO, SIGNALS, PRIORITY, FS_CONSTANTS] {
        for (name, value) in list {
            out.set(JsString::from(*name), *value as f64, false, context)?;
        }
    }
    for (name, value) in [
        ("RTLD_LAZY", 1),
        ("RTLD_NOW", 2),
        (
            "RTLD_GLOBAL",
            if cfg!(target_os = "macos") { 8 } else { 256 },
        ),
        ("RTLD_LOCAL", if cfg!(target_os = "macos") { 4 } else { 0 }),
    ] {
        out.set(JsString::from(name), value, false, context)?;
    }
    Ok(out.into())
}
