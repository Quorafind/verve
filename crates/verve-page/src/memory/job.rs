//! 同一宿主的总 Job 包含多个独立页面 Job。两个层级均限制提交量。

use std::{
    fs::File,
    io::{self, IsTerminal, Read, Write},
    os::windows::io::{AsHandle, AsRawHandle, FromRawHandle, OwnedHandle},
    process::{Child, Command},
    ptr,
    sync::OnceLock,
};
use windows_sys::Win32::Foundation::{DuplicateHandle, HANDLE};
use windows_sys::Win32::System::{
    JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, IsProcessInJob, JOB_OBJECT_LIMIT_JOB_MEMORY,
        JOB_OBJECT_LIMIT_PROCESS_MEMORY, JOBOBJECT_BASIC_LIMIT_INFORMATION,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        QueryInformationJobObject, SetInformationJobObject,
    },
    Threading::GetCurrentProcess,
};

use super::{MIB, parse_limit_or};

const SETTING: &str = "VERVE_GLOBAL_MEMORY_MIB";
#[cfg(target_pointer_width = "64")]
const DEFAULT: usize = 4096 * MIB;
#[cfg(target_pointer_width = "32")]
const DEFAULT: usize = 2048 * MIB;
// 旧版只发送单字节。版本不符时在读取文档之前立即拒绝。
const READY: u8 = 0xA8;
const JOB_OBJECT_QUERY: u32 = 0x0004;

// SDK 把该查询标为 Reserved11。结构和编号与 Microsoft hcsshim 一致：
// https://github.com/microsoft/hcsshim/blob/main/internal/winapi/jobobject.go
const MEMORY_USAGE_INFORMATION: i32 = 28;
#[repr(C)]
#[derive(Default)]
struct MemoryUsage {
    current: u64,
    peak: u64,
}

// 一个渲染进程只接收一次。句柄随进程生存，不把管道中的整数视为可关闭的
// OwnedHandle。异常输入也不会让渲染器关闭其他资源的句柄。
static RENDERER_POOL: OnceLock<(usize, usize)> = OnceLock::new();

fn send_ready(child: &mut Child, job: &OwnedHandle) -> io::Result<()> {
    let mut remote = ptr::null_mut();
    // SAFETY: 仅在子进程中创建不可继承、只可查询的副本，宿主不得关闭其数值。
    // 若复制被拒，仍保留两层硬限，只关闭主动观测。
    if unsafe {
        DuplicateHandle(
            GetCurrentProcess(),
            job.as_raw_handle(),
            child.as_raw_handle(),
            &mut remote,
            JOB_OBJECT_QUERY,
            0,
            0,
        )
    } == 0
    {
        remote = ptr::null_mut();
    }
    let input = child.stdin.as_mut().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "missing renderer stdin pipe")
    })?;
    let mut message = [READY; 1 + size_of::<usize>()];
    message[1..].copy_from_slice(&(remote as usize).to_le_bytes());
    input.write_all(&message)
}

fn observe_pool(handle: HANDLE) {
    if handle.is_null() {
        return;
    }
    let mut member = 0;
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    // SAFETY: 核验当前进程属于该 Job。由系统验证句柄，输出区与 SDK 类型一致。
    let valid = unsafe {
        IsProcessInJob(GetCurrentProcess(), handle, &mut member) != 0
            && member != 0
            && QueryInformationJobObject(
                handle,
                JobObjectExtendedLimitInformation,
                ptr::from_mut(&mut limits).cast(),
                size_of_val(&limits) as u32,
                ptr::null_mut(),
            ) != 0
    };
    if valid
        && limits.BasicLimitInformation.LimitFlags & JOB_OBJECT_LIMIT_JOB_MEMORY != 0
        && limits.JobMemoryLimit != 0
    {
        let _ = RENDERER_POOL.set((handle as usize, limits.JobMemoryLimit));
    }
}

/// 同一宿主的所有渲染器及其后代的当前提交和总限额，单位为字节。
/// 不支持查询时不推测用量。传空句柄会查询当前进程最内层的单页 Job。
pub(super) fn usage() -> Option<(usize, usize)> {
    let &(handle, limit) = RENDERER_POOL.get()?;
    let mut sample = MemoryUsage::default();
    let mut returned = 0;
    // SAFETY: 总 Job 句柄在进程生命周期内有效，结构为两个连续的 64 位计数。
    let success = unsafe {
        QueryInformationJobObject(
            handle as HANDLE,
            MEMORY_USAGE_INFORMATION,
            ptr::from_mut(&mut sample).cast(),
            size_of_val(&sample) as u32,
            &mut returned,
        )
    };
    if success == 0 || returned as usize != size_of_val(&sample) {
        return None;
    }
    Some((usize::try_from(sample.current).ok()?, limit))
}

fn create_job(bytes: usize, per_page: bool) -> io::Result<OwnedHandle> {
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION {
        BasicLimitInformation: JOBOBJECT_BASIC_LIMIT_INFORMATION {
            LimitFlags: JOB_OBJECT_LIMIT_JOB_MEMORY,
            ..Default::default()
        },
        JobMemoryLimit: bytes,
        ..Default::default()
    };
    if per_page {
        limits.BasicLimitInformation.LimitFlags |= JOB_OBJECT_LIMIT_PROCESS_MEMORY;
        limits.ProcessMemoryLimit = bytes;
    }
    // SAFETY: 无名、不可继承的 Job，指针和长度来自同一 SDK 结构。
    unsafe {
        let raw = CreateJobObjectW(ptr::null(), ptr::null());
        if raw.is_null() {
            return Err(io::Error::last_os_error());
        }
        let job = OwnedHandle::from_raw_handle(raw);
        if SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            ptr::from_ref(&limits).cast(),
            size_of_val(&limits) as u32,
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(job)
    }
}

pub(super) fn spawn(command: &mut Command) -> io::Result<Child> {
    static GLOBAL: OnceLock<OwnedHandle> = OnceLock::new();
    let job = match GLOBAL.get() {
        Some(job) => job,
        None => {
            let bytes =
                parse_limit_or(std::env::var_os(SETTING).as_deref(), DEFAULT).ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("{SETTING} must be an integer of at least 64 MiB"),
                    )
                })?;
            let candidate = create_job(bytes, false)?;
            // 并发首开仅使用胜出的 Job，其他候选句柄自动关闭。
            GLOBAL.get_or_init(|| candidate)
        }
    };
    spawn_in(job, command)
}

fn spawn_in(job: &OwnedHandle, command: &mut Command) -> io::Result<Child> {
    let mut child = command.spawn()?;
    // SAFETY: 在调用期间持有总 Job 与子进程的有效句柄，宿主不加入。
    let result =
        if unsafe { AssignProcessToJobObject(job.as_raw_handle(), child.as_raw_handle()) } == 0 {
            Err(io::Error::last_os_error())
        } else {
            send_ready(&mut child, job)
        };
    if let Err(error) = result {
        drop(child.stdin.take());
        let _ = child.kill();
        child.wait()?;
        return Err(error);
    }
    Ok(child)
}

pub(super) fn wait_and_limit(bytes: usize) -> io::Result<()> {
    let stdin = io::stdin();
    if stdin.is_terminal() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected renderer pipe",
        ));
    }
    // Electron 稍后会复制并重定向标准句柄，不让 Stdin 缓冲区预读 Boot。
    let mut byte = [0];
    let mut pipe = File::from(stdin.as_handle().try_clone_to_owned()?);
    pipe.read_exact(&mut byte)?;
    if byte != [READY] {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid renderer handshake",
        ));
    }
    let mut remote = [0; size_of::<usize>()];
    pipe.read_exact(&mut remote)?;
    observe_pool(usize::from_le_bytes(remote) as HANDLE);
    attach_job(bytes)
}

pub(super) fn attach_job(bytes: usize) -> io::Result<()> {
    let job = create_job(bytes, true)?;
    // SAFETY: 当前进程伪句柄无需关闭。未设 KILL_ON_JOB_CLOSE，成员存续时仍保留限额。
    if unsafe { AssignProcessToJobObject(job.as_raw_handle(), GetCurrentProcess()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::BufRead, process::Stdio, sync::mpsc, time::Duration};
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc, VirtualFree,
    };

    const ROLE: &str = "VERVE_TEST_GLOBAL_JOB_ROLE";

    fn commit(mib: usize, hold: impl FnOnce()) -> bool {
        // SAFETY: 只申请本进程匿名页，不访问内容，在回调结束后释放。
        unsafe {
            let ptr = VirtualAlloc(
                ptr::null(),
                mib * MIB,
                MEM_RESERVE | MEM_COMMIT,
                PAGE_READWRITE,
            );
            if ptr.is_null() {
                return false;
            }
            hold();
            assert_ne!(VirtualFree(ptr, 0, MEM_RELEASE), 0);
        }
        true
    }

    fn pause() {
        println!("waiting for host");
        io::stdout().flush().unwrap();
        io::stdin().read_exact(&mut [0]).unwrap();
    }

    struct Probe(Child);

    impl Probe {
        fn start(job: &OwnedHandle, role: &str) -> Self {
            let mut probe = Self(
                spawn_in(
                    job,
                    Command::new(std::env::current_exe().unwrap())
                        .args([
                            "--exact",
                            "memory::job::tests::shared_commit_limit",
                            "--nocapture",
                            "--test-threads=1",
                        ])
                        .env(ROLE, role)
                        .env(super::super::SETTING, "128")
                        .stdin(Stdio::piped())
                        .stdout(Stdio::piped()),
                )
                .unwrap(),
            );
            let stdout = probe.0.stdout.take().unwrap();
            let (tx, rx) = mpsc::channel();
            std::thread::spawn(move || {
                for line in io::BufReader::new(stdout).lines().map_while(Result::ok) {
                    if line.ends_with("waiting for host") {
                        let _ = tx.send(());
                    }
                }
            });
            rx.recv_timeout(Duration::from_secs(10)).unwrap();
            probe
        }

        fn resume(mut self) {
            self.0.stdin.take().unwrap().write_all(&[1]).unwrap();
            let start = std::time::Instant::now();
            while start.elapsed() < Duration::from_secs(10) {
                if let Some(status) = self.0.try_wait().unwrap() {
                    assert!(status.success());
                    return;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            panic!("renderer probe timed out");
        }
    }

    impl Drop for Probe {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[test]
    fn shared_commit_limit() {
        if let Ok(role) = std::env::var(ROLE) {
            super::super::limit_renderer_process().unwrap();
            if role == "first" {
                assert!(commit(96, pause));
            } else {
                let (live, limit) = usage().expect("query global renderer Job");
                assert_eq!(limit, 160 * MIB, "must not return the 128 MiB page limit");
                assert!(live >= 96 * MIB, "missing sibling commit: {live}");
                assert!(commit(4, || {}));
                assert!(!commit(96, || {}));
                pause();
                let (released, same_limit) = usage().expect("query after sibling exit");
                assert_eq!(limit, same_limit);
                assert!(
                    live.saturating_sub(released) >= 90 * MIB,
                    "{live} -> {released}"
                );
                assert!(commit(96, || {}));
            }
            return;
        }
        // 每个子进程都能单独提交 96 MiB，合计 192 MiB 超出总 Job。
        assert_eq!(usage(), None);
        let job = create_job(160 * MIB, false).unwrap();
        let first = Probe::start(&job, "first");
        let second = Probe::start(&job, "second");
        assert!(commit(192, || {}));
        first.resume();
        second.resume();
    }
}
