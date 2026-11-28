//! What the operating system says of this process, for [`crate::memtrace`]: the working set and
//! private bytes, the threads, the heaps, and where the working set lies (the program's own image,
//! other images, private memory, mapped files and sections).

/// The process's figures as `(name, value)`: bytes, unless the name says otherwise.
#[cfg(windows)]
pub(crate) fn process() -> Vec<(String, u64)> {
    let mut out = Vec::new();
    counters(&mut out);
    for (at, name) in verve::alloc_tag::NAMES.iter().enumerate() {
        out.push((
            format!("tagseen_{name}"),
            u64::from(verve::alloc_tag::seen(at)),
        ));
    }
    let count = threads(&mut out);
    out.push(("threads".into(), count));
    heaps(&mut out);
    messages::fields(&mut out);
    working_set(&mut out);
    #[cfg(feature = "alloc-trace")]
    allocations(&mut out);
    out
}

/// Elsewhere the trace knows only which phase tags were opened: the working set, the threads, the
/// heaps and the messages are read through Windows' interfaces.
#[cfg(not(windows))]
pub(crate) fn process() -> Vec<(String, u64)> {
    verve::alloc_tag::NAMES
        .iter()
        .enumerate()
        .map(|(at, name)| {
            (
                format!("tagseen_{name}"),
                u64::from(verve::alloc_tag::seen(at)),
            )
        })
        .collect()
}

/// What each kind of thread has allocated and not freed, as `alloc_<kind>` (and the most it had
/// at once as `allocpeak_<kind>`), by the kinds [`threads`] names, and under each tag
/// (`alloc_<kind>_<tag>`, `allocpeak_<kind>_<tag>`, where it is over 64 KB); `alloc_total` is the
/// sum. A peak is the sum of its threads' own, which may not have come together.
#[cfg(all(windows, feature = "alloc-trace"))]
fn allocations(out: &mut Vec<(String, u64)>) {
    use std::collections::BTreeMap;
    let mut live: BTreeMap<(String, Option<usize>), (i64, i64)> = BTreeMap::new();
    let mut total = 0;
    for (id, tag, bytes, peak) in crate::alloc_trace::by_thread() {
        // SAFETY: only calls the system with handles it makes and closes.
        let kind = unsafe { thread_kind(id) };
        let kind = if kind == "unreadable" {
            "ended".into()
        } else {
            kind
        };
        for key in [(kind.clone(), None), (kind, Some(tag))] {
            let entry = live.entry(key).or_default();
            entry.0 += bytes;
            entry.1 += peak;
        }
        total += bytes;
    }
    for ((kind, tag), (bytes, peak)) in live {
        let name = match tag {
            None => kind,
            Some(tag) if bytes.max(peak) > 64 << 10 => {
                format!("{kind}_{}", verve::alloc_tag::NAMES[tag])
            }
            Some(_) => continue,
        };
        out.push((format!("alloc_{name}"), bytes.max(0) as u64));
        out.push((format!("allocpeak_{name}"), peak.max(0) as u64));
    }
    out.push(("alloc_total".into(), total.max(0) as u64));
}

#[cfg(windows)]
fn counters(out: &mut Vec<(String, u64)>) {
    use windows_sys::Win32::System::ProcessStatus::{
        GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    // SAFETY: `c` is zeroed and given the size the call needs.
    let c = unsafe {
        let mut c: PROCESS_MEMORY_COUNTERS_EX = std::mem::zeroed();
        c.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
        GetProcessMemoryInfo(GetCurrentProcess(), (&raw mut c).cast(), c.cb);
        c
    };
    out.push(("ws".into(), c.WorkingSetSize as u64));
    out.push(("ws_peak".into(), c.PeakWorkingSetSize as u64));
    out.push(("private".into(), c.PrivateUsage as u64));
}

/// How many threads the process has, and (as `thr_<name>`) how many of each name: the name the
/// thread gave itself, without its trailing number, or `@<module>` of its start address when it
/// has none (a thread a driver or the system made).
#[cfg(windows)]
fn threads(out: &mut Vec<(String, u64)>) -> u64 {
    use std::collections::BTreeMap;
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcessId;

    let mut names: BTreeMap<String, u64> = BTreeMap::new();
    let mut cpu: BTreeMap<String, u64> = BTreeMap::new();
    let mut count = 0;
    // SAFETY: a snapshot handle, closed below; the entry is sized as the calls need.
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            return 0;
        }
        let me = GetCurrentProcessId();
        let mut entry: THREADENTRY32 = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<THREADENTRY32>() as u32;
        let mut more = Thread32First(snapshot, &mut entry) != 0;
        while more {
            if entry.th32OwnerProcessID == me {
                count += 1;
                let kind = thread_kind(entry.th32ThreadID);
                *cpu.entry(kind.clone()).or_default() += thread_cpu_ms(entry.th32ThreadID);
                *names.entry(kind).or_default() += 1;
            }
            more = Thread32Next(snapshot, &mut entry) != 0;
        }
        CloseHandle(snapshot);
    }
    out.extend(
        names
            .into_iter()
            .map(|(name, n)| (format!("thr_{name}"), n)),
    );
    // Milliseconds of processor time (kernel and user) the threads of a kind have used in all, of
    // those still alive: the difference of two lines is what the kind used between them.
    out.extend(
        cpu.into_iter()
            .map(|(name, ms)| (format!("cpu_ms_{name}"), ms)),
    );
    count
}

/// The processor time (kernel and user) the thread has used, in milliseconds.
///
/// # Safety
///
/// Only calls the system with handles it makes and closes.
#[cfg(windows)]
unsafe fn thread_cpu_ms(id: u32) -> u64 {
    use windows_sys::Win32::Foundation::{CloseHandle, FILETIME};
    use windows_sys::Win32::System::Threading::{GetThreadTimes, OpenThread};

    // SAFETY: the handle is closed; the four FILETIMEs are out-pointers.
    unsafe {
        let thread = OpenThread(0x0800, 0, id);
        if thread.is_null() {
            return 0;
        }
        let zero = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let (mut created, mut exited, mut kernel, mut user) = (zero, zero, zero, zero);
        let ok = GetThreadTimes(thread, &mut created, &mut exited, &mut kernel, &mut user) != 0;
        CloseHandle(thread);
        let ticks = |t: FILETIME| u64::from(t.dwHighDateTime) << 32 | u64::from(t.dwLowDateTime);
        if ok {
            (ticks(kernel) + ticks(user)) / 10_000
        } else {
            0
        }
    }
}

/// What a thread calls itself, without a trailing number, or the module its code started in.
///
/// # Safety
///
/// Only calls the system with handles it makes and closes.
#[cfg(windows)]
unsafe fn thread_kind(id: u32) -> String {
    use windows_sys::Win32::Foundation::{CloseHandle, LocalFree};
    use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleA, GetProcAddress};
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, GetThreadDescription, OpenThread,
    };

    type Query = unsafe extern "system" fn(isize, u32, *mut usize, u32, *mut u32) -> i32;

    // SAFETY: handles are closed; the description is freed with `LocalFree`; the query's
    // signature is `NtQueryInformationThread`'s.
    unsafe {
        let thread = OpenThread(0x0040 | 0x0800, 0, id);
        if thread.is_null() {
            return "unreadable".into();
        }
        let mut text = std::ptr::null_mut();
        let mut name = String::new();
        if GetThreadDescription(thread, &mut text) >= 0 && !text.is_null() {
            let mut len = 0;
            while *text.add(len) != 0 {
                len += 1;
            }
            name = String::from_utf16_lossy(std::slice::from_raw_parts(text, len));
            LocalFree(text.cast());
        }
        let kind = if name.is_empty() {
            let mut start = 0usize;
            let query = GetProcAddress(
                GetModuleHandleA(c"ntdll.dll".as_ptr().cast()),
                c"NtQueryInformationThread".as_ptr().cast(),
            );
            let found = query.is_some_and(|query| {
                let query: Query = std::mem::transmute(query);
                let mut got = 0;
                query(
                    thread as isize,
                    9,
                    &mut start,
                    size_of::<usize>() as u32,
                    &mut got,
                ) >= 0
            });
            if found {
                format!("@{}", module_of(GetCurrentProcess(), start as *mut _))
            } else {
                "@unknown".into()
            }
        } else {
            name.trim_end_matches(|c: char| c.is_ascii_digit() || c == '-' || c == ' ')
                .replace(' ', "_")
        };
        CloseHandle(thread);
        kind
    }
}

/// What the process's heaps (the one the allocator uses, and any a library made) have handed out
/// and hold.
#[cfg(windows)]
fn heaps(out: &mut Vec<(String, u64)>) {
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::System::Memory::{GetProcessHeaps, HEAP_SUMMARY, HeapSummary};

    // SAFETY: the buffer holds as many handles as the call said, and each summary is sized.
    let (allocated, committed, count) = unsafe {
        let wanted = GetProcessHeaps(0, std::ptr::null_mut());
        let mut heaps: Vec<HANDLE> = vec![std::ptr::null_mut(); wanted as usize + 8];
        let got =
            (GetProcessHeaps(heaps.len() as u32, heaps.as_mut_ptr()) as usize).min(heaps.len());
        let (mut allocated, mut committed) = (0u64, 0u64);
        for heap in heaps.iter().take(got) {
            let mut summary: HEAP_SUMMARY = std::mem::zeroed();
            summary.cb = std::mem::size_of::<HEAP_SUMMARY>() as u32;
            if HeapSummary(*heap, 0, &mut summary) != 0 {
                allocated += summary.cbAllocated as u64;
                committed += summary.cbCommitted as u64;
            }
        }
        (allocated, committed, got as u64)
    };
    out.push(("heaps".into(), count));
    out.push(("heap_allocated".into(), allocated));
    out.push(("heap_committed".into(), committed));
}

/// One page of `QueryWorkingSetEx`'s answer.
#[cfg(windows)]
#[repr(C)]
#[derive(Clone, Copy)]
struct PageState {
    address: usize,
    attributes: usize,
}

/// The sizes, by kind of memory, of the committed address space and of what of it is in the
/// working set.
#[cfg(windows)]
#[derive(Default)]
struct Kinds {
    ws_exe: u64,
    ws_dll: u64,
    ws_private: u64,
    ws_mapped: u64,
    commit_exe: u64,
    commit_dll: u64,
    commit_private: u64,
    commit_mapped: u64,
}

#[cfg(windows)]
const PAGE: usize = 4096;
#[cfg(windows)]
const BATCH: usize = 8192;

/// How many bytes of `size` from `base` are in the working set.
///
/// # Safety
///
/// `process` is a handle of this process with query rights; the pages are only asked about.
#[cfg(windows)]
unsafe fn resident_bytes(
    process: windows_sys::Win32::Foundation::HANDLE,
    base: usize,
    size: usize,
    batch: &mut Vec<PageState>,
) -> u64 {
    use windows_sys::Win32::System::ProcessStatus::K32QueryWorkingSetEx;

    let mut resident = 0u64;
    let mut at = base;
    while at < base + size {
        batch.clear();
        let end = (at + BATCH * PAGE).min(base + size);
        batch.extend((at..end).step_by(PAGE).map(|address| PageState {
            address,
            attributes: 0,
        }));
        let bytes = std::mem::size_of_val(batch.as_slice()) as u32;
        // SAFETY: `batch` is `bytes` long and is filled in by the call.
        if unsafe { K32QueryWorkingSetEx(process, batch.as_mut_ptr().cast(), bytes) } != 0 {
            let valid = batch.iter().filter(|p| p.attributes & 1 != 0).count();
            resident += (valid * PAGE) as u64;
        }
        at = end;
    }
    resident
}

/// The file name, in lower case, of the image mapped at `base`.
///
/// # Safety
///
/// `process` is a handle of this process with query rights.
#[cfg(windows)]
unsafe fn module_of(
    process: windows_sys::Win32::Foundation::HANDLE,
    base: *mut std::ffi::c_void,
) -> String {
    use windows_sys::Win32::System::ProcessStatus::GetMappedFileNameW;

    let mut name = [0u16; 520];
    // SAFETY: `name` is as long as the call is told.
    let n = unsafe { GetMappedFileNameW(process, base, name.as_mut_ptr(), name.len() as u32) };
    let path = String::from_utf16_lossy(&name[..(n as usize).min(name.len())]);
    path.rsplit('\\').next().unwrap_or("").to_lowercase()
}

/// Walks the address space and says how much of the working set is in each kind of memory:
/// `ws_exe` (the program's own image), `ws_dll` (other images), `ws_dll_<name>` (the biggest of
/// them), `ws_private` and `ws_mapped` (files and sections, which hold what drivers and the
/// graphics stack share), with `commit_*` the committed size of each.
#[cfg(windows)]
fn working_set(out: &mut Vec<(String, u64)>) {
    use std::collections::HashMap;
    use windows_sys::Win32::System::Memory::{MEMORY_BASIC_INFORMATION, VirtualQuery};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    const COMMIT: u32 = 0x1000;
    const PRIVATE: u32 = 0x2_0000;
    const MAPPED: u32 = 0x4_0000;
    const IMAGE: u32 = 0x100_0000;

    let exe = std::env::current_exe()
        .ok()
        .and_then(|path| path.file_name().map(|n| n.to_string_lossy().to_lowercase()))
        .unwrap_or_default();
    let mut kinds = Kinds::default();
    let mut by_module: HashMap<String, u64> = HashMap::new();
    let mut batch: Vec<PageState> = Vec::with_capacity(BATCH);
    let mut address = 0usize;
    // SAFETY: the process pseudo-handle needs no closing; every pointer is to a buffer of the size
    // passed with it; the queried addresses are only asked about, never read.
    unsafe {
        let me = GetCurrentProcess();
        loop {
            let mut info: MEMORY_BASIC_INFORMATION = std::mem::zeroed();
            if VirtualQuery(
                address as *const _,
                &mut info,
                std::mem::size_of::<MEMORY_BASIC_INFORMATION>(),
            ) == 0
            {
                break;
            }
            let (base, size) = (info.BaseAddress as usize, info.RegionSize);
            if info.State == COMMIT && size > 0 {
                let resident = resident_bytes(me, base, size, &mut batch);
                let committed = size as u64;
                match info.Type {
                    IMAGE => {
                        let file = module_of(me, info.AllocationBase);
                        if file == exe {
                            kinds.ws_exe += resident;
                            kinds.commit_exe += committed;
                        } else {
                            kinds.ws_dll += resident;
                            kinds.commit_dll += committed;
                            *by_module.entry(file).or_default() += resident;
                        }
                    }
                    MAPPED => {
                        kinds.ws_mapped += resident;
                        kinds.commit_mapped += committed;
                    }
                    PRIVATE => {
                        kinds.ws_private += resident;
                        kinds.commit_private += committed;
                    }
                    _ => {}
                }
            }
            let next = base.wrapping_add(size);
            if size == 0 || next <= address || next > 0x7FFF_FFFF_FFFF {
                break;
            }
            address = next;
        }
    }
    for (name, value) in [
        ("ws_exe", kinds.ws_exe),
        ("ws_dll", kinds.ws_dll),
        ("ws_private", kinds.ws_private),
        ("ws_mapped", kinds.ws_mapped),
        ("commit_exe", kinds.commit_exe),
        ("commit_dll", kinds.commit_dll),
        ("commit_private", kinds.commit_private),
        ("commit_mapped", kinds.commit_mapped),
    ] {
        out.push((name.into(), value));
    }
    let mut modules: Vec<(String, u64)> = by_module.into_iter().collect();
    modules.sort_by_key(|(name, bytes)| (std::cmp::Reverse(*bytes), name.clone()));
    for (name, bytes) in modules.into_iter().take(15) {
        out.push((format!("ws_dll_{name}"), bytes));
    }
}

/// The messages the calling thread's windows were sent or took off its queue, counted by number
/// (`msg_post_<hex>`: taken by `GetMessage`, `msg_sent_<hex>`: sent to a window procedure by
/// another thread or by the thread itself), for the trace to say what wakes the shell's OS thread
/// while nothing is drawn. Well known numbers: 0x0113 `WM_TIMER`, 0x000F `WM_PAINT`, 0x0200
/// `WM_MOUSEMOVE`, 0x003D `WM_GETOBJECT` (accessibility), 0x0001 .. `WM_CREATE`; the ones from
/// 0x0400 are an application's own (GPUI's "a task is waiting" is one).
#[cfg(windows)]
pub mod messages {
    use std::sync::atomic::{AtomicU32, Ordering};

    use windows_sys::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
    use windows_sys::Win32::System::Threading::GetCurrentThreadId;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CWPSTRUCT, CallNextHookEx, MSG, SetWindowsHookExW, WH_CALLWNDPROC, WH_GETMESSAGE,
    };

    const SPACE: usize = 0x1_0000;
    static POSTED: [AtomicU32; SPACE] = [const { AtomicU32::new(0) }; SPACE];
    static SENT: [AtomicU32; SPACE] = [const { AtomicU32::new(0) }; SPACE];

    unsafe extern "system" fn taken(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        // PM_REMOVE: a message taken off the queue, not one only looked at.
        if code >= 0 && wparam == 1 && lparam != 0 {
            // SAFETY: for `WH_GETMESSAGE` the system passes a `MSG` as `lparam`.
            let message = unsafe { (*(lparam as *const MSG)).message };
            POSTED[(message as usize) & (SPACE - 1)].fetch_add(1, Ordering::Relaxed);
        }
        // SAFETY: the next hook's chain, as the system gave it.
        unsafe { CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam) }
    }

    unsafe extern "system" fn sent(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        if code >= 0 && lparam != 0 {
            // SAFETY: for `WH_CALLWNDPROC` the system passes a `CWPSTRUCT` as `lparam`.
            let message = unsafe { (*(lparam as *const CWPSTRUCT)).message };
            SENT[(message as usize) & (SPACE - 1)].fetch_add(1, Ordering::Relaxed);
        }
        // SAFETY: as above.
        unsafe { CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam) }
    }

    /// Counts the calling thread's messages from now on. Call it on the thread whose windows are
    /// to be counted, only when the trace is on.
    pub fn count_this_thread() {
        // SAFETY: both hooks are of this thread, in this module's code, which stays loaded.
        unsafe {
            let thread = GetCurrentThreadId();
            SetWindowsHookExW(WH_GETMESSAGE, Some(taken), std::ptr::null_mut(), thread);
            SetWindowsHookExW(WH_CALLWNDPROC, Some(sent), std::ptr::null_mut(), thread);
        }
    }

    /// The totals and the busiest numbers of each kind, as the trace's fields.
    pub(crate) fn fields(out: &mut Vec<(String, u64)>) {
        for (label, table) in [("post", &POSTED), ("sent", &SENT)] {
            let mut seen: Vec<(u32, usize)> = Vec::new();
            let mut total = 0u64;
            for (message, count) in table.iter().enumerate() {
                let count = count.load(Ordering::Relaxed);
                if count != 0 {
                    total += u64::from(count);
                    seen.push((count, message));
                }
            }
            if total == 0 {
                continue;
            }
            out.push((format!("msg_{label}_total"), total));
            seen.sort_unstable_by(|a, b| b.cmp(a));
            for (count, message) in seen.into_iter().take(10) {
                out.push((format!("msg_{label}_{message:04x}"), u64::from(count)));
            }
        }
    }
}
