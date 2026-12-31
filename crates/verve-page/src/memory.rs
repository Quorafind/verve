//! 文档和同一宿主启动的全部渲染器分层限额，宿主本身不加入 Job。
//! JS 在安全点回收，Windows Job 另管文档进程及其后代的提交量。

use std::{
    ffi::OsStr,
    sync::{
        OnceLock,
        atomic::{AtomicU8, Ordering},
    },
};

#[cfg(feature = "renderer-process")]
use std::{
    io,
    path::PathBuf,
    process::{Child, Command},
};

mod cold;
pub use cold::park;
pub(crate) use cold::trim_unused;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum Pressure {
    #[default]
    Normal,
    Trim,
    Collect,
    Critical,
}

/// 仅在已有的事件循环安全点采样，不给已休眠页面增加轮询。
#[derive(Default)]
pub(crate) struct Monitor {
    level: Pressure,
    checked: Option<std::time::Instant>,
    acted: Option<std::time::Instant>,
}

impl Monitor {
    /// 回收动作限频期间仍按实际压力决定缓存保留时间。
    pub(crate) fn level(&self) -> Pressure {
        self.level
    }

    pub(crate) fn poll(&mut self) -> Pressure {
        let now = std::time::Instant::now();
        if self
            .checked
            .is_some_and(|t| now.duration_since(t).as_millis() < 500)
        {
            return Pressure::Normal;
        }
        self.checked = Some(now);
        if let Some((used, limit)) = process_memory_usage() {
            return self.update(used, limit, now);
        }
        Pressure::Normal
    }

    pub(crate) fn update(
        &mut self,
        used: usize,
        limit: usize,
        now: std::time::Instant,
    ) -> Pressure {
        use Pressure::*;
        let percent = used as u128 * 100 / limit.max(1) as u128;
        // 进入 70/85/93%，下降至少 5 个百分点才退级，避免在阈值附近连续 GC。
        let old = self.level;
        self.level = match percent {
            93.. => Critical,
            88.. if old == Critical => Critical,
            85.. => Collect,
            80.. if old >= Collect => Collect,
            70.. => Trim,
            65.. if old >= Trim => Trim,
            _ => Normal,
        };
        let cooldown = if self.level == Critical { 3 } else { 10 };
        if self.level == Normal
            || (self.level <= old
                && self
                    .acted
                    .is_some_and(|t| now.duration_since(t).as_secs() < cooldown))
        {
            return Normal;
        }
        self.acted = Some(now);
        self.level
    }
}

#[cfg(all(windows, feature = "renderer-process"))]
mod job;

/// 查询当前进程（或 Windows 全局渲染池 Job）的实时内存占用与限额。
fn process_memory_usage() -> Option<(usize, usize)> {
    #[cfg(all(windows, feature = "renderer-process"))]
    {
        job::usage()
    }
    #[cfg(unix)]
    {
        let used = verve_sandbox::memory::current_memory_usage()?;
        let limit = configured_limit().unwrap_or(DEFAULT);
        Some((used, limit))
    }
    #[cfg(not(any(unix, all(windows, feature = "renderer-process"))))]
    {
        None
    }
}

/// 从宿主启动文档进程，保留 stdin 管道用于后续页面协议。
#[cfg(feature = "renderer-process")]
pub fn spawn_renderer(command: &mut Command) -> io::Result<Child> {
    verve_sandbox::scrub_command_env(command);
    #[cfg(windows)]
    return job::spawn(command);
    #[cfg(not(windows))]
    command.spawn()
}

/// 在子进程启动后启用统一的内核态 OS 沙箱（macOS Seatbelt / Linux seccomp-bpf / Windows Job UI + 低完整性令牌）。
#[cfg(feature = "renderer-process")]
pub fn harden_renderer_sandbox(
    policy: &verve_sandbox::OsSandboxPolicy,
) -> io::Result<verve_sandbox::OsSandboxReport> {
    use verve_sandbox::OsSandbox;
    verve_sandbox::PlatformOsSandbox::new(policy.clone())
        .harden_current_process()
        .map_err(io::Error::from)
}

/// Lock-free single-frame credit shared by browser and Electron renderer workers.
///
/// Only the presentation thread takes frames (`take`) and only the IPC reader thread returns
/// credit (`consumed`), guaranteeing at most one frame in flight at a time so shared-memory
/// tile buffers cannot be overwritten before the host finishes decoding.
pub struct FrameCredit(AtomicU8);

impl FrameCredit {
    const READY: u8 = 0;
    const BUSY: u8 = 1;
    const DEFERRED: u8 = 2;

    pub fn new() -> Self {
        Self(AtomicU8::new(Self::READY))
    }

    pub fn take<T>(&self, visible: bool, take_view: impl FnOnce() -> Option<T>) -> Option<T> {
        if !visible {
            drop(take_view());
            let _ = self.0.compare_exchange(
                Self::DEFERRED,
                Self::BUSY,
                Ordering::AcqRel,
                Ordering::Acquire,
            );
            return None;
        }
        let state = self.0.compare_exchange(
            Self::BUSY,
            Self::DEFERRED,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
        if state != Err(Self::READY) {
            return None;
        }
        let view = take_view()?;
        self.0.store(Self::BUSY, Ordering::Release);
        Some(view)
    }

    pub fn consumed(&self) -> bool {
        self.0.swap(Self::READY, Ordering::AcqRel) == Self::DEFERRED
    }
}

impl Default for FrameCredit {
    fn default() -> Self {
        Self::new()
    }
}

/// 使用默认 `PageRenderer` 策略收紧当前网页渲染子进程的内核态 OS 沙箱。
#[cfg(feature = "renderer-process")]
pub fn harden_page_renderer_sandbox(allow_outbound_network: bool) -> io::Result<()> {
    let policy = verve_sandbox::OsSandboxPolicy::for_page_renderer(None, allow_outbound_network);
    let _ = harden_renderer_sandbox(&policy)?;
    Ok(())
}

/// 使用 `ElectronRenderer` 策略收紧沙箱化 Electron 渲染子进程的内核态 OS 沙箱，仅放行
/// 应用只读资源与指定的缓存/用户数据目录，阻断其余宿主文件系统写入与高危系统调用。
#[cfg(feature = "renderer-process")]
pub fn harden_electron_renderer_sandbox(
    read_only_paths: Vec<PathBuf>,
    writable_paths: Vec<PathBuf>,
    allow_outbound_network: bool,
) -> io::Result<()> {
    let mut policy = verve_sandbox::OsSandboxPolicy::for_electron_renderer(
        "verve-electron-renderer",
        allow_outbound_network,
    );
    policy.read_only_paths = read_only_paths;
    policy.writable_paths = writable_paths;
    let _ = harden_renderer_sandbox(&policy)?;
    Ok(())
}

const SETTING: &str = "VERVE_RENDERER_MEMORY_MIB";
const MIB: usize = 1024 * 1024;
const DEFAULT: usize = 1024 * MIB;
const MINIMUM: usize = 64 * MIB;

fn parse_limit(value: Option<&OsStr>) -> Option<usize> {
    parse_limit_or(value, DEFAULT)
}

fn parse_limit_or(value: Option<&OsStr>, default: usize) -> Option<usize> {
    let Some(value) = value else {
        return Some(default);
    };
    let bytes = value.to_str()?.parse::<usize>().ok()?.checked_mul(MIB)?;
    (bytes >= MINIMUM).then_some(bytes)
}

// 一个进程只读取一次。即使应用稍后改写环境，运行时和系统边界也使用同一份配置。
fn configured_limit() -> Option<usize> {
    static LIMIT: OnceLock<Option<usize>> = OnceLock::new();
    *LIMIT.get_or_init(|| parse_limit(std::env::var_os(SETTING).as_deref()))
}

/// 为文档 JS 堆和已登记的外部内存保留四分之三，给布局、图像和其他线程留余量。
/// 单进程嵌入时也使用 JS 预算，不能把整个应用放入一个页面的系统限额。
pub fn configure_page(runtime: &mut verve::Runtime) {
    let bytes = configured_limit().unwrap_or(DEFAULT);
    let limits = runtime.context().runtime_limits_mut();
    let target = bytes / 4 * 3;
    limits.set_heap_size_limit(Some(limits.heap_size_limit().unwrap_or(target).min(target)));
}

/// 仅在已确认文档子进程身份之后、读入页面和初始化字体之前调用一次。
/// 显式配置无效或 Windows 无法附加 Job 时拒绝启动该文档。
#[cfg(feature = "renderer-process")]
pub fn limit_renderer_process() -> io::Result<()> {
    let bytes = configured_limit().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{SETTING} must be an integer of at least 64 MiB"),
        )
    })?;
    #[cfg(windows)]
    job::wait_and_limit(bytes)?;
    #[cfg(not(windows))]
    {
        #[cfg(unix)]
        verve_sandbox::memory::prime_memory_monitor();
        // 非 Windows 渲染子进程同样执行 rlimit（禁用核心转储、约束文件句柄上限）与
        // Linux PR_SET_NO_NEW_PRIVS；更严格的 Seatbelt/seccomp 由具体角色在字体初始化后按策略收紧。
        let mut policy =
            verve_sandbox::OsSandboxPolicy::for_page_renderer(Some(bytes as u64), true);
        policy.enforce_kernel_sandbox = false;
        let _ = harden_renderer_sandbox(&policy)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pool_pressure_escalates_immediately_and_does_not_thrash() {
        use Pressure::*;
        let mut monitor = Monitor::default();
        let now = std::time::Instant::now();
        assert_eq!(monitor.update(69, 100, now), Normal);
        assert_eq!(monitor.update(70, 100, now), Trim);
        assert_eq!(monitor.update(69, 100, now), Normal);
        assert_eq!(monitor.update(70, 100, now), Normal);
        assert_eq!(monitor.update(85, 100, now), Collect);
        assert_eq!(monitor.update(93, 100, now), Critical);
        assert_eq!(monitor.update(91, 100, now), Normal);
        let later = now + std::time::Duration::from_secs(3);
        assert_eq!(monitor.update(91, 100, later), Critical);
        assert_eq!(monitor.update(55, 100, later), Normal);
        assert_eq!(monitor.level, Normal);
    }

    #[test]
    fn page_limit_has_a_bounded_default_and_rejects_invalid_overrides() {
        assert_eq!(parse_limit(None), Some(DEFAULT));
        assert_eq!(parse_limit(Some(OsStr::new("64"))), Some(MINIMUM));
        for bad in ["", "0", "12", "-128", "64.5", "18446744073709551615"] {
            assert_eq!(parse_limit(Some(OsStr::new(bad))), None);
        }
    }

    #[test]
    fn page_limit_never_loosens_an_existing_runtime_limit() {
        let mut runtime = verve::Runtime::new_web();
        configure_page(&mut runtime);
        let configured = configured_limit().unwrap_or(DEFAULT);
        assert_eq!(
            runtime.context().runtime_limits().heap_size_limit(),
            Some(configured / 4 * 3)
        );
        runtime
            .context()
            .runtime_limits_mut()
            .set_heap_size_limit(Some(MIB));
        configure_page(&mut runtime);
        assert_eq!(
            runtime.context().runtime_limits().heap_size_limit(),
            Some(MIB)
        );
    }

    #[test]
    fn frame_credit_coalesces_views_and_respects_visibility() {
        let credit = FrameCredit::new();
        assert_eq!(credit.take(true, || Some(1)), Some(1));
        assert!(!credit.consumed());
        assert_eq!(credit.take(true, || None::<u64>), None);
        assert_eq!(credit.take(true, || Some(2)), Some(2));
        let mut slot = Some(3);
        assert_eq!(credit.take(true, || slot.take()), None);
        assert_eq!(slot, Some(3));
        assert!(credit.consumed());
        assert!(!credit.consumed());
        assert_eq!(credit.take(true, || slot.take()), Some(3));
        slot = Some(4);
        assert_eq!(credit.take(false, || slot.take()), None);
        assert!(slot.is_none());
    }

    #[cfg(all(windows, feature = "renderer-process"))]
    #[test]
    fn native_limit_only_applies_to_the_renderer() {
        use std::process::Command;
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc, VirtualFree,
        };
        const CHILD: &str = "VERVE_TEST_JOB_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "memory::tests::native_limit_only_applies_to_the_renderer",
                    "--nocapture",
                ])
                .env(SETTING, "128")
                .env(CHILD, "1")
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            assert!(String::from_utf8_lossy(&output.stdout).contains("renderer job enforced"));
            return;
        }
        job::attach_job(configured_limit().unwrap()).unwrap();
        // SAFETY: 仅在独立测试进程申请匿名页。不触碰页面，成功预留的区域立即归还。
        let can_commit = |bytes| unsafe {
            let ptr = VirtualAlloc(
                std::ptr::null(),
                bytes,
                MEM_RESERVE | MEM_COMMIT,
                PAGE_READWRITE,
            );
            if ptr.is_null() {
                return false;
            }
            assert_ne!(VirtualFree(ptr, 0, MEM_RELEASE), 0);
            true
        };
        assert!(can_commit(4 * MIB));
        assert!(!can_commit(192 * MIB));
        assert!(can_commit(4 * MIB));
        println!("renderer job enforced");
    }
}
