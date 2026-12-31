//! Unified Windows OS process sandboxing: Win32 Job Objects (pool + per-process commit caps +
//! `KILL_ON_JOB_CLOSE` + `JOBOBJECT_BASIC_UI_RESTRICTIONS`) and Low-Integrity / Restricted Token
//! privilege dropping.

use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::process::Child;
use std::ptr;

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
use windows_sys::Win32::Security::{
    AdjustTokenPrivileges, AllocateAndInitializeSid, CreateRestrictedToken, DISABLE_MAX_PRIVILEGE,
    FreeSid, SECURITY_MANDATORY_LABEL_AUTHORITY, SID_AND_ATTRIBUTES, SetTokenInformation,
    TOKEN_ADJUST_DEFAULT, TOKEN_ADJUST_PRIVILEGES, TOKEN_ASSIGN_PRIMARY, TOKEN_DUPLICATE,
    TOKEN_MANDATORY_LABEL, TOKEN_QUERY, TokenIntegrityLevel,
};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, IsProcessInJob, JOB_OBJECT_LIMIT_ACTIVE_PROCESS,
    JOB_OBJECT_LIMIT_JOB_MEMORY, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOB_OBJECT_LIMIT_PROCESS_MEMORY, JOB_OBJECT_UILIMIT_DESKTOP,
    JOB_OBJECT_UILIMIT_DISPLAYSETTINGS, JOB_OBJECT_UILIMIT_EXITWINDOWS,
    JOB_OBJECT_UILIMIT_GLOBALATOMS, JOB_OBJECT_UILIMIT_HANDLES, JOB_OBJECT_UILIMIT_READCLIPBOARD,
    JOB_OBJECT_UILIMIT_SYSTEMPARAMETERS, JOB_OBJECT_UILIMIT_WRITECLIPBOARD,
    JOBOBJECT_BASIC_LIMIT_INFORMATION, JOBOBJECT_BASIC_UI_RESTRICTIONS,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectBasicUIRestrictions,
    JobObjectExtendedLimitInformation, QueryInformationJobObject, SetInformationJobObject,
};
use windows_sys::Win32::System::SystemServices::{SE_GROUP_INTEGRITY, SECURITY_MANDATORY_LOW_RID};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

use crate::{OsSandboxError, OsSandboxPolicy, OsSandboxReport};

/// Configuration for creating a Win32 Job Object shared by page renderers and extension workers.
#[derive(Clone, Copy, Debug, Default)]
pub struct JobConfig {
    pub job_memory_bytes: Option<usize>,
    pub process_memory_bytes: Option<usize>,
    pub max_active_processes: Option<u32>,
    pub kill_on_job_close: bool,
    pub restrict_ui: bool,
}

// SDK marks this query Reserved11; matches Microsoft hcsshim / verve-page.
const MEMORY_USAGE_INFORMATION: i32 = 28;

#[repr(C)]
#[derive(Default)]
struct MemoryUsage {
    current: u64,
    peak: u64,
}

/// Creates an unnamed, non-inheritable Win32 Job Object configured with memory, process, and UI
/// restrictions.
pub fn create_job(config: JobConfig) -> io::Result<OwnedHandle> {
    let mut flags = 0u32;
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION {
        BasicLimitInformation: JOBOBJECT_BASIC_LIMIT_INFORMATION::default(),
        ..Default::default()
    };
    if let Some(bytes) = config.job_memory_bytes {
        flags |= JOB_OBJECT_LIMIT_JOB_MEMORY;
        limits.JobMemoryLimit = bytes;
    }
    if let Some(bytes) = config.process_memory_bytes {
        flags |= JOB_OBJECT_LIMIT_PROCESS_MEMORY;
        limits.ProcessMemoryLimit = bytes;
    }
    if let Some(procs) = config.max_active_processes {
        flags |= JOB_OBJECT_LIMIT_ACTIVE_PROCESS;
        limits.BasicLimitInformation.ActiveProcessLimit = procs.max(1);
    }
    if config.kill_on_job_close {
        flags |= JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    }
    limits.BasicLimitInformation.LimitFlags = flags;

    // SAFETY: Creates an unnamed non-inheritable Job Object and configures valid SDK structs.
    unsafe {
        let raw = CreateJobObjectW(ptr::null(), ptr::null());
        if raw.is_null() {
            return Err(io::Error::last_os_error());
        }
        let job = OwnedHandle::from_raw_handle(raw);
        if flags != 0
            && SetInformationJobObject(
                job.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                ptr::from_ref(&limits).cast(),
                size_of_val(&limits) as u32,
            ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        if config.restrict_ui {
            apply_ui_restrictions(job.as_raw_handle())?;
        }
        Ok(job)
    }
}

/// Applies strict Win32 UI isolation restrictions to an existing Job Object handle.
#[expect(
    clippy::not_unsafe_ptr_arg_deref,
    reason = "Win32 checks the opaque job handle without dereferencing it"
)]
pub fn apply_ui_restrictions(job: HANDLE) -> io::Result<()> {
    let ui = JOBOBJECT_BASIC_UI_RESTRICTIONS {
        UIRestrictionsClass: JOB_OBJECT_UILIMIT_DESKTOP
            | JOB_OBJECT_UILIMIT_DISPLAYSETTINGS
            | JOB_OBJECT_UILIMIT_EXITWINDOWS
            | JOB_OBJECT_UILIMIT_GLOBALATOMS
            | JOB_OBJECT_UILIMIT_HANDLES
            | JOB_OBJECT_UILIMIT_READCLIPBOARD
            | JOB_OBJECT_UILIMIT_SYSTEMPARAMETERS
            | JOB_OBJECT_UILIMIT_WRITECLIPBOARD,
    };
    // SAFETY: `job` is a valid Job handle and `ui` matches `JobObjectBasicUIRestrictions`.
    if unsafe {
        SetInformationJobObject(
            job,
            JobObjectBasicUIRestrictions,
            ptr::from_ref(&ui).cast(),
            size_of_val(&ui) as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Assigns `process` (a valid process handle) to `job`.
#[expect(
    clippy::not_unsafe_ptr_arg_deref,
    reason = "Win32 checks the opaque process handle without dereferencing it"
)]
pub fn assign_process(job: &OwnedHandle, process: HANDLE) -> io::Result<()> {
    // SAFETY: Caller passes valid Job and Process handles.
    if unsafe { AssignProcessToJobObject(job.as_raw_handle(), process) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Assigns the current process to a fresh Job Object configured by `config`.
pub fn attach_current_process_job(config: JobConfig) -> io::Result<OwnedHandle> {
    let job = create_job(config)?;
    // SAFETY: `GetCurrentProcess()` returns the current process pseudo-handle.
    assign_process(&job, unsafe { GetCurrentProcess() })?;
    Ok(job)
}

/// Verifies `handle` is a Job containing the current process and returns its `JobMemoryLimit`.
#[expect(
    clippy::not_unsafe_ptr_arg_deref,
    reason = "Win32 checks the opaque job handle without dereferencing it"
)]
pub fn validate_pool_job(handle: HANDLE) -> Option<usize> {
    if handle.is_null() {
        return None;
    }
    let mut member = 0;
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    // SAFETY: OS validates `handle`; output buffer matches `JobObjectExtendedLimitInformation`.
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
    (valid
        && limits.BasicLimitInformation.LimitFlags & JOB_OBJECT_LIMIT_JOB_MEMORY != 0
        && limits.JobMemoryLimit != 0)
        .then_some(limits.JobMemoryLimit)
}

/// Queries live committed memory bytes for a Job handle.
#[expect(
    clippy::not_unsafe_ptr_arg_deref,
    reason = "Win32 checks the opaque job handle without dereferencing it"
)]
pub fn query_job_memory_usage(handle: HANDLE) -> Option<usize> {
    let mut sample = MemoryUsage::default();
    let mut returned = 0;
    // SAFETY: `handle` is a valid queryable Job handle; `MemoryUsage` is two contiguous u64s.
    let ok = unsafe {
        QueryInformationJobObject(
            handle,
            MEMORY_USAGE_INFORMATION,
            ptr::from_mut(&mut sample).cast(),
            size_of_val(&sample) as u32,
            &mut returned,
        )
    };
    if ok == 0 || returned as usize != size_of_val(&sample) {
        return None;
    }
    usize::try_from(sample.current).ok()
}

/// Attaches a post-spawn Win32 Job Object reflecting `policy` to `child` and returns its
/// [`OwnedHandle`] so `KILL_ON_JOB_CLOSE` stays active for the lifetime of the guard.
pub fn attach_child_job_owned(
    policy: &OsSandboxPolicy,
    child: &Child,
) -> Result<OwnedHandle, OsSandboxError> {
    let mem = policy.max_memory_bytes.map(|b| b as usize);
    let job = create_job(JobConfig {
        job_memory_bytes: mem,
        process_memory_bytes: mem,
        max_active_processes: policy.max_processes,
        kill_on_job_close: policy.kill_on_job_close,
        restrict_ui: policy.restrict_ui,
    })?;
    assign_process(&job, child.as_raw_handle())?;
    Ok(job)
}

fn set_low_integrity(token: HANDLE) -> io::Result<()> {
    let authority = SECURITY_MANDATORY_LABEL_AUTHORITY;
    let mut sid = ptr::null_mut();
    // SAFETY: Allocates the well-known Low Integrity SID (`S-1-16-4096`).
    if unsafe {
        AllocateAndInitializeSid(
            &authority,
            1,
            SECURITY_MANDATORY_LOW_RID as u32,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            &mut sid,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let label = TOKEN_MANDATORY_LABEL {
        Label: SID_AND_ATTRIBUTES {
            Sid: sid,
            Attributes: SE_GROUP_INTEGRITY as u32,
        },
    };
    // SAFETY: `label` holds a valid `TOKEN_MANDATORY_LABEL` pointing to `sid`.
    let set_ok = unsafe {
        SetTokenInformation(
            token,
            TokenIntegrityLevel,
            ptr::from_ref(&label).cast(),
            size_of::<TOKEN_MANDATORY_LABEL>() as u32,
        )
    };
    // SAFETY: `sid` was allocated by `AllocateAndInitializeSid`.
    unsafe { FreeSid(sid) };
    if set_ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Creates a primary Restricted Token (`CreateRestrictedToken(DISABLE_MAX_PRIVILEGE)`) lowered to
/// Low Integrity (`S-1-16-4096`) for launching heavily confined Windows child processes via
/// `CreateProcessAsUserW`.
pub fn create_restricted_low_integrity_token() -> io::Result<OwnedHandle> {
    let mut current: HANDLE = ptr::null_mut();
    // SAFETY: Opens the current process token for duplication and restriction.
    if unsafe {
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_DUPLICATE | TOKEN_QUERY | TOKEN_ADJUST_DEFAULT | TOKEN_ASSIGN_PRIMARY,
            &mut current,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let mut restricted: HANDLE = ptr::null_mut();
    // SAFETY: Derives a restricted token stripping privileges via `DISABLE_MAX_PRIVILEGE`.
    let ok = unsafe {
        CreateRestrictedToken(
            current,
            DISABLE_MAX_PRIVILEGE,
            0,
            ptr::null(),
            0,
            ptr::null(),
            0,
            ptr::null(),
            &mut restricted,
        )
    };
    // SAFETY: `current` was opened by `OpenProcessToken`.
    unsafe { CloseHandle(current) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `restricted` is a fresh valid Win32 token handle owned by this function.
    let owned = unsafe { OwnedHandle::from_raw_handle(restricted) };
    set_low_integrity(owned.as_raw_handle())?;
    Ok(owned)
}

/// Drops all token privileges and lowers the current process token integrity level to Low
/// Integrity (`S-1-16-4096`) so compromised child processes cannot modify Medium-Integrity user
/// files or registry keys.
pub fn drop_privileges_and_lower_integrity() -> io::Result<()> {
    let mut token: HANDLE = ptr::null_mut();
    // SAFETY: Opens the current process token with privilege and integrity adjustment rights.
    if unsafe {
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_ADJUST_PRIVILEGES | TOKEN_ADJUST_DEFAULT,
            &mut token,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: A successful OpenProcessToken call transfers ownership to us.
    let token = unsafe { OwnedHandle::from_raw_handle(token) };
    // SAFETY: `DisableAllPrivileges = 1` disables every privilege on the token.
    let _ = unsafe {
        AdjustTokenPrivileges(
            token.as_raw_handle(),
            1,
            ptr::null(),
            0,
            ptr::null_mut(),
            ptr::null_mut(),
        )
    };
    set_low_integrity(token.as_raw_handle())
}

pub(crate) fn harden_current_process(
    policy: &OsSandboxPolicy,
    report: &mut OsSandboxReport,
) -> Result<(), OsSandboxError> {
    let mem = policy.max_memory_bytes.map(|b| b as usize);
    let config = JobConfig {
        job_memory_bytes: mem,
        process_memory_bytes: mem,
        max_active_processes: policy.max_processes,
        kill_on_job_close: false,
        restrict_ui: policy.restrict_ui,
    };
    if mem.is_some() || policy.max_processes.is_some() || policy.restrict_ui {
        match attach_current_process_job(config) {
            Ok(_job) => {
                report.windows_job_applied = true;
                report.memory_capped = mem.is_some();
                report.windows_ui_restricted = policy.restrict_ui;
            }
            Err(err) if policy.strict_kernel_sandbox => return Err(err.into()),
            Err(_) => {}
        }
    }
    if policy.lower_token_integrity {
        match drop_privileges_and_lower_integrity() {
            Ok(()) => report.windows_restricted_token = true,
            Err(err) if policy.strict_kernel_sandbox => return Err(err.into()),
            Err(_) => {}
        }
    }
    Ok(())
}
