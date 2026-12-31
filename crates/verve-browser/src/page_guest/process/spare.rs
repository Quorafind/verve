//! 预热备用渲染进程池（Spare Renderer Pool）。
//!
//! 在交互式桌面模式（`Mode::Desktop` / `Mode::Rune`）下始终异步维护至多 1 个干净空闲子进程
//! （`--verve-renderer --spare`），提前完成进程创建、动态库加载、JS Realm 快照预热与系统字体初始化，
//! 不携带任何站点 URL、Cookie、Profile 或扩展上下文。被标签认领后立即在后台补充下一个备用进程；
//! 宿主退出时 `stdin` 管道关闭，空闲备用进程收到 EOF 后自行退出，不留孤儿进程。

use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::thread;

use super::{Mode, ROLE, SPARE, Settings};

struct SparePool {
    ready: Mutex<Option<Child>>,
    spawning: AtomicBool,
}

impl Default for SparePool {
    fn default() -> Self {
        Self {
            ready: Mutex::new(None),
            spawning: AtomicBool::new(false),
        }
    }
}

fn pool() -> &'static SparePool {
    static POOL: OnceLock<SparePool> = OnceLock::new();
    POOL.get_or_init(SparePool::default)
}

fn enabled(settings: &Settings) -> bool {
    if !matches!(settings.mode, Mode::Desktop | Mode::Rune) {
        return false;
    }
    match std::env::var_os("VERVE_SPARE_RENDERER") {
        Some(val) => !matches!(
            val.to_string_lossy().trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "off" | "no"
        ),
        None => true,
    }
}

/// 异步预热 1 个干净备用渲染进程（若池为空且未在预热中）。
pub(super) fn warm(settings: &'static Settings) {
    if !enabled(settings) {
        return;
    }
    let pool = pool();
    if pool
        .ready
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .is_some()
    {
        return;
    }
    if pool.spawning.swap(true, Ordering::AcqRel) {
        return;
    }
    let spawned = thread::Builder::new()
        .name("spare-renderer-warm".into())
        .stack_size(512 * 1024)
        .spawn(move || {
            let child = verve_page::memory::spawn_renderer(
                Command::new(&settings.executable)
                    .arg(ROLE)
                    .arg(SPARE)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::inherit()),
            );
            if let Ok(mut child) = child {
                let alive = matches!(child.try_wait(), Ok(None));
                if alive {
                    let mut slot = pool.ready.lock().unwrap_or_else(PoisonError::into_inner);
                    if slot.is_none() {
                        *slot = Some(child);
                    } else {
                        drop(child.stdin.take());
                        let _ = child.kill();
                        let _ = child.wait();
                    }
                } else {
                    let _ = child.wait();
                }
            }
            pool.spawning.store(false, Ordering::Release);
        });
    if spawned.is_err() {
        pool.spawning.store(false, Ordering::Release);
    }
}

/// 尝试认领一个已预热的空闲渲染进程；无论是否命中都会在后台补充下一个备用进程。
pub(super) fn take(settings: &'static Settings) -> Option<Child> {
    if !enabled(settings) {
        return None;
    }
    let candidate = pool()
        .ready
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take();
    warm(settings);
    let mut child = candidate?;
    if matches!(child.try_wait(), Ok(None)) {
        Some(child)
    } else {
        let _ = child.wait();
        None
    }
}
