//! 运行时动态加载 Windows `mfplat.dll` 与 `d3d11.dll`。
//!
//! 严禁静态导入 `mfplat.lib` / `d3d11.lib`：在未安装 Media Feature Pack 的 Windows N/KN
//! 系统上，静态导入会导致进程启动阶段即崩溃；全部符号经 `LoadLibraryExW(LOAD_LIBRARY_SEARCH_SYSTEM32)`
//! 与 `GetProcAddress` 解析，缺失时返回 `None` 优雅退回 `UnsupportedMedia`。

use std::ffi::c_void;
use std::sync::{Arc, OnceLock};

use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE, D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL,
    D3D_FEATURE_LEVEL_10_0, D3D_FEATURE_LEVEL_10_1, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_FLAG, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
    D3D11_SDK_VERSION, ID3D11Device, ID3D11DeviceContext,
};
use windows::Win32::Media::MediaFoundation::{
    IMFAsyncCallback, IMFAsyncResult, IMFAttributes, IMFDXGIDeviceManager, IMFMediaBuffer,
    IMFMediaEventQueue, IMFMediaType, IMFPresentationDescriptor, IMFSample, IMFStreamDescriptor,
};
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows::core::{HRESULT, IUnknown, Interface, PCSTR, Result as WinResult, s, w};

type FnMfStartup = unsafe extern "system" fn(u32, u32) -> HRESULT;
type FnMfShutdown = unsafe extern "system" fn() -> HRESULT;
type FnMfCreateAttributes = unsafe extern "system" fn(*mut *mut c_void, u32) -> HRESULT;
type FnMfCreateDxgiDeviceManager = unsafe extern "system" fn(*mut u32, *mut *mut c_void) -> HRESULT;
type FnMfCreateAsyncResult =
    unsafe extern "system" fn(*mut c_void, *mut c_void, *mut c_void, *mut *mut c_void) -> HRESULT;
type FnMfInvokeCallback = unsafe extern "system" fn(*mut c_void) -> HRESULT;
type FnMfCreateEventQueue = unsafe extern "system" fn(*mut *mut c_void) -> HRESULT;
type FnMfCreateMediaType = unsafe extern "system" fn(*mut *mut c_void) -> HRESULT;
type FnMfCreateMemoryBuffer = unsafe extern "system" fn(u32, *mut *mut c_void) -> HRESULT;
type FnMfCreatePresentationDescriptor =
    unsafe extern "system" fn(u32, *const *mut c_void, *mut *mut c_void) -> HRESULT;
type FnMfCreateSample = unsafe extern "system" fn(*mut *mut c_void) -> HRESULT;
type FnMfCreateStreamDescriptor =
    unsafe extern "system" fn(u32, u32, *const *mut c_void, *mut *mut c_void) -> HRESULT;
type FnD3d11CreateDevice = unsafe extern "system" fn(
    *mut c_void,
    D3D_DRIVER_TYPE,
    HMODULE,
    D3D11_CREATE_DEVICE_FLAG,
    *const D3D_FEATURE_LEVEL,
    u32,
    u32,
    *mut *mut c_void,
    *mut D3D_FEATURE_LEVEL,
    *mut *mut c_void,
) -> HRESULT;

/// 运行时解析成功的 Media Foundation + D3D11 动态入口表。
pub(crate) struct MfLibrary {
    mf_startup: FnMfStartup,
    mf_shutdown: FnMfShutdown,
    mf_create_attributes: FnMfCreateAttributes,
    mf_create_dxgi_device_manager: FnMfCreateDxgiDeviceManager,
    mf_create_async_result: FnMfCreateAsyncResult,
    mf_invoke_callback: FnMfInvokeCallback,
    mf_create_event_queue: FnMfCreateEventQueue,
    mf_create_media_type: FnMfCreateMediaType,
    mf_create_memory_buffer: FnMfCreateMemoryBuffer,
    mf_create_presentation_descriptor: FnMfCreatePresentationDescriptor,
    mf_create_sample: FnMfCreateSample,
    mf_create_stream_descriptor: FnMfCreateStreamDescriptor,
    d3d11_create_device: FnD3d11CreateDevice,
}

// SAFETY: 结构体仅保存常驻系统 DLL 的不可变函数指针，跨线程共享调用安全。
unsafe impl Send for MfLibrary {}
// SAFETY: 同上，函数指针为只读且无内部可变状态。
unsafe impl Sync for MfLibrary {}

static MF_LIB: OnceLock<Option<Arc<MfLibrary>>> = OnceLock::new();

impl MfLibrary {
    /// 加载并缓存系统 `mfplat.dll` 与 `d3d11.dll`；任一缺失则返回 `None`。
    pub(crate) fn load() -> Option<Arc<Self>> {
        MF_LIB.get_or_init(Self::try_load).clone()
    }

    fn try_load() -> Option<Arc<Self>> {
        // SAFETY: 仅从 System32 搜索并加载系统 DLL，不释放句柄避免 MF 工作线程卸载竞态。
        let mfplat =
            unsafe { LoadLibraryExW(w!("mfplat.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32) }.ok()?;
        // SAFETY: 同上，加载系统 d3d11.dll。
        let d3d11 =
            unsafe { LoadLibraryExW(w!("d3d11.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32) }.ok()?;

        // SAFETY: 各导出符号名与微软官方 Win32 ABI 签名完全一致，均来自系统 mfplat.dll / d3d11.dll。
        unsafe {
            Some(Arc::new(Self {
                mf_startup: resolve(mfplat, s!("MFStartup"))?,
                mf_shutdown: resolve(mfplat, s!("MFShutdown"))?,
                mf_create_attributes: resolve(mfplat, s!("MFCreateAttributes"))?,
                mf_create_dxgi_device_manager: resolve(mfplat, s!("MFCreateDXGIDeviceManager"))?,
                mf_create_async_result: resolve(mfplat, s!("MFCreateAsyncResult"))?,
                mf_invoke_callback: resolve(mfplat, s!("MFInvokeCallback"))?,
                mf_create_event_queue: resolve(mfplat, s!("MFCreateEventQueue"))?,
                mf_create_media_type: resolve(mfplat, s!("MFCreateMediaType"))?,
                mf_create_memory_buffer: resolve(mfplat, s!("MFCreateMemoryBuffer"))?,
                mf_create_presentation_descriptor: resolve(
                    mfplat,
                    s!("MFCreatePresentationDescriptor"),
                )?,
                mf_create_sample: resolve(mfplat, s!("MFCreateSample"))?,
                mf_create_stream_descriptor: resolve(mfplat, s!("MFCreateStreamDescriptor"))?,
                d3d11_create_device: resolve(d3d11, s!("D3D11CreateDevice"))?,
            }))
        }
    }

    pub(crate) fn startup(&self, version: u32, flags: u32) -> WinResult<()> {
        // SAFETY: 经 `GetProcAddress` 验证的 `MFStartup` 函数指针。
        unsafe { (self.mf_startup)(version, flags).ok() }
    }

    pub(crate) fn shutdown(&self) -> WinResult<()> {
        // SAFETY: 与 `startup()` 成对调用的 `MFShutdown`。
        unsafe { (self.mf_shutdown)().ok() }
    }

    pub(crate) fn create_attributes(&self, initial_size: u32) -> WinResult<IMFAttributes> {
        let mut raw: *mut c_void = std::ptr::null_mut();
        // SAFETY: `raw` 为有效输出指针；成功时由 MF 赋予一个初始引用计数。
        unsafe {
            (self.mf_create_attributes)(&mut raw, initial_size).ok()?;
            IMFAttributes::from_raw_borrowed(&raw)
                .map(|borrowed| {
                    let owned = borrowed.clone();
                    drop(IMFAttributes::from_raw(raw));
                    owned
                })
                .ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_POINTER))
        }
    }

    pub(crate) fn create_dxgi_device_manager(&self) -> WinResult<(u32, IMFDXGIDeviceManager)> {
        let mut token = 0u32;
        let mut raw: *mut c_void = std::ptr::null_mut();
        // SAFETY: `token` 与 `raw` 均为有效栈地址；成功时 `raw` 持有新 COM 对象引用。
        unsafe {
            (self.mf_create_dxgi_device_manager)(&mut token, &mut raw).ok()?;
            let manager = IMFDXGIDeviceManager::from_raw(raw);
            Ok((token, manager))
        }
    }

    pub(crate) fn create_async_result(
        &self,
        object: Option<&IUnknown>,
        callback: Option<&IMFAsyncCallback>,
        state: Option<&IUnknown>,
    ) -> WinResult<IMFAsyncResult> {
        let mut raw: *mut c_void = std::ptr::null_mut();
        let obj_ptr = object.map_or(std::ptr::null_mut(), Interface::as_raw);
        let cb_ptr = callback.map_or(std::ptr::null_mut(), Interface::as_raw);
        let st_ptr = state.map_or(std::ptr::null_mut(), Interface::as_raw);
        // SAFETY: 传入指针为有效 COM 接口指针或空指针；成功时 `raw` 为带引用计数的 `IMFAsyncResult`。
        unsafe {
            (self.mf_create_async_result)(obj_ptr, cb_ptr, st_ptr, &mut raw).ok()?;
            Ok(IMFAsyncResult::from_raw(raw))
        }
    }

    pub(crate) fn invoke_callback(&self, result: &IMFAsyncResult) -> WinResult<()> {
        // SAFETY: `result` 为有效 `IMFAsyncResult` COM 对象。
        unsafe { (self.mf_invoke_callback)(result.as_raw()).ok() }
    }

    pub(crate) fn create_event_queue(&self) -> WinResult<IMFMediaEventQueue> {
        let mut raw: *mut c_void = std::ptr::null_mut();
        // SAFETY: `raw` 为有效输出指针，成功时接管 MF 返回的 COM 引用。
        unsafe {
            (self.mf_create_event_queue)(&mut raw).ok()?;
            Ok(IMFMediaEventQueue::from_raw(raw))
        }
    }

    pub(crate) fn create_media_type(&self) -> WinResult<IMFMediaType> {
        let mut raw: *mut c_void = std::ptr::null_mut();
        // SAFETY: `raw` 为有效输出指针，成功时接管 MF 返回的 COM 引用。
        unsafe {
            (self.mf_create_media_type)(&mut raw).ok()?;
            Ok(IMFMediaType::from_raw(raw))
        }
    }

    pub(crate) fn create_memory_buffer(&self, max_len: u32) -> WinResult<IMFMediaBuffer> {
        let mut raw: *mut c_void = std::ptr::null_mut();
        // SAFETY: `raw` 为有效输出指针，成功时接管 MF 返回的 COM 引用。
        unsafe {
            (self.mf_create_memory_buffer)(max_len, &mut raw).ok()?;
            Ok(IMFMediaBuffer::from_raw(raw))
        }
    }

    pub(crate) fn create_sample(&self) -> WinResult<IMFSample> {
        let mut raw: *mut c_void = std::ptr::null_mut();
        // SAFETY: `raw` 为有效输出指针，成功时接管 MF 返回的 COM 引用。
        unsafe {
            (self.mf_create_sample)(&mut raw).ok()?;
            Ok(IMFSample::from_raw(raw))
        }
    }

    pub(crate) fn create_stream_descriptor(
        &self,
        stream_id: u32,
        types: &[IMFMediaType],
    ) -> WinResult<IMFStreamDescriptor> {
        let ptrs: Vec<*mut c_void> = types.iter().map(Interface::as_raw).collect();
        let mut raw: *mut c_void = std::ptr::null_mut();
        // SAFETY: `ptrs` 中的指针在本次调用期间均由 `types` 保活；成功时接管返回的 COM 引用。
        unsafe {
            (self.mf_create_stream_descriptor)(
                stream_id,
                ptrs.len() as u32,
                ptrs.as_ptr(),
                &mut raw,
            )
            .ok()?;
            Ok(IMFStreamDescriptor::from_raw(raw))
        }
    }

    pub(crate) fn create_presentation_descriptor(
        &self,
        descs: &[IMFStreamDescriptor],
    ) -> WinResult<IMFPresentationDescriptor> {
        let ptrs: Vec<*mut c_void> = descs.iter().map(Interface::as_raw).collect();
        let mut raw: *mut c_void = std::ptr::null_mut();
        // SAFETY: `ptrs` 中的指针在本次调用期间均由 `descs` 保活；成功时接管返回的 COM 引用。
        unsafe {
            (self.mf_create_presentation_descriptor)(ptrs.len() as u32, ptrs.as_ptr(), &mut raw)
                .ok()?;
            Ok(IMFPresentationDescriptor::from_raw(raw))
        }
    }

    /// 创建支持 BGRA + 视频加速的 D3D11 设备；硬件不可用时自动退回 WARP 软件设备。
    pub(crate) fn create_d3d11_device(&self) -> WinResult<(ID3D11Device, ID3D11DeviceContext)> {
        let hw_flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT;
        if let Ok(pair) = self.try_create_d3d11(D3D_DRIVER_TYPE_HARDWARE, hw_flags) {
            return Ok(pair);
        }
        if let Ok(pair) =
            self.try_create_d3d11(D3D_DRIVER_TYPE_HARDWARE, D3D11_CREATE_DEVICE_BGRA_SUPPORT)
        {
            return Ok(pair);
        }
        self.try_create_d3d11(D3D_DRIVER_TYPE_WARP, D3D11_CREATE_DEVICE_BGRA_SUPPORT)
    }

    fn try_create_d3d11(
        &self,
        driver: D3D_DRIVER_TYPE,
        flags: D3D11_CREATE_DEVICE_FLAG,
    ) -> WinResult<(ID3D11Device, ID3D11DeviceContext)> {
        const LEVELS: [D3D_FEATURE_LEVEL; 4] = [
            D3D_FEATURE_LEVEL_11_1,
            D3D_FEATURE_LEVEL_11_0,
            D3D_FEATURE_LEVEL_10_1,
            D3D_FEATURE_LEVEL_10_0,
        ];
        let mut dev_raw: *mut c_void = std::ptr::null_mut();
        let mut ctx_raw: *mut c_void = std::ptr::null_mut();
        let mut chosen = D3D_FEATURE_LEVEL_11_0;
        // SAFETY: 所有指针均指向有效栈内存或常量数组；成功时接管返回的 COM 引用。
        unsafe {
            (self.d3d11_create_device)(
                std::ptr::null_mut(),
                driver,
                HMODULE::default(),
                flags,
                LEVELS.as_ptr(),
                LEVELS.len() as u32,
                D3D11_SDK_VERSION,
                &mut dev_raw,
                &mut chosen,
                &mut ctx_raw,
            )
            .ok()?;
            Ok((
                ID3D11Device::from_raw(dev_raw),
                ID3D11DeviceContext::from_raw(ctx_raw),
            ))
        }
    }
}

/// 从已加载模块中解析指定符号并转换为函数指针 `T`。
///
/// # Safety
/// 调用方必须保证 `T` 的调用约定、参数和返回值类型与该导出符号的 Win32 ABI 一致。
unsafe fn resolve<T: Copy>(module: HMODULE, name: PCSTR) -> Option<T> {
    // SAFETY: `module` 由 `LoadLibraryExW` 返回，`name` 为静态 NUL 结尾 ASCII 字符串。
    let proc = unsafe { GetProcAddress(module, name) }?;
    // SAFETY: 由调用方契约保证函数指针 ABI 与 `T` 匹配。
    Some(unsafe { std::mem::transmute_copy(&proc) })
}
