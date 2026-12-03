//! 自定义 COM `IMFByteStream` + `IMFAttributes`，将 Media Foundation 的读取请求完全桥接到
//! Verve 的 [`MediaByteSource`]（经 `Document::fetch_media` / `Loader` / `blob:` / `data:`），
//! 彻底禁止 Media Foundation 自行联网。

use std::ffi::c_void;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};

use windows::Win32::Foundation::{E_FAIL, E_INVALIDARG, E_NOTIMPL, E_POINTER, S_OK, TRUE};
use windows::Win32::Media::MediaFoundation::{
    IMFAsyncCallback, IMFAsyncResult, IMFAttributes, IMFAttributes_Impl, IMFByteStream,
    IMFByteStream_Impl, MF_ATTRIBUTE_TYPE, MF_ATTRIBUTES_MATCH_TYPE, MF_BYTESTREAM_CONTENT_TYPE,
    MF_BYTESTREAM_ORIGIN_NAME, MF_E_SHUTDOWN, MFBYTESTREAM_DOES_NOT_USE_NETWORK,
    MFBYTESTREAM_IS_READABLE, MFBYTESTREAM_IS_SEEKABLE, MFBYTESTREAM_SEEK_ORIGIN, msoBegin,
    msoCurrent,
};
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use windows::core::{
    BOOL, Error as WinError, GUID, HRESULT, HSTRING, IUnknown, Interface, PCWSTR, PWSTR, Ref,
    Result as WinResult, implement,
};

use super::loader::MfLibrary;
use crate::media::MediaByteSource;

/// `MF_E_BYTESTREAM_UNKNOWN_LENGTH` (0xC00D36B8)。
const MF_E_BYTESTREAM_UNKNOWN_LENGTH: HRESULT = HRESULT(0xC00D_36B8_u32 as i32);

/// 在 `IMFAsyncResult` 附带的 `IMFAttributes` 中保存单次异步读取字节数的私有属性 GUID。
const ATTR_BYTES_READ: GUID = GUID::from_u128(0x7c9f_8e11_4b4a_4a92_9b88_51a6_40f3_1d01);

/// 异步读取工作线程任务：不依赖 `ManagedByteStream` 生命周期，可安全在后台线程运行。
struct AsyncReadTask {
    offset: u64,
    dest_addr: usize,
    len: usize,
    result: IMFAsyncResult,
    result_attrs: IMFAttributes,
    source: MediaByteSource,
    mf: Arc<MfLibrary>,
    closed: Arc<AtomicBool>,
    io_lock: Arc<Mutex<()>>,
    pos: Arc<Mutex<u64>>,
    attrs: IMFAttributes,
}

// SAFETY: `IMFAsyncResult` 与 `IMFAttributes` 为 Media Foundation 的自由线程（MTA）COM 对象，
// `dest_addr` 仅在 `BeginRead` 到 `MFInvokeCallback` 期间持 `io_lock` 且未关闭时访问，跨线程发送安全。
unsafe impl Send for AsyncReadTask {}

impl AsyncReadTask {
    fn run(self) {
        let mut tmp = vec![0u8; self.len];
        let outcome = if self.closed.load(Ordering::Acquire) {
            Err(io::Error::new(io::ErrorKind::Interrupted, "closed"))
        } else {
            let _ = self.source.probe().map(|meta| {
                if let Some(mime) = meta.content_type.as_deref() {
                    set_attr_string(&self.attrs, &MF_BYTESTREAM_CONTENT_TYPE, mime);
                }
            });
            self.source.read_at(self.offset, &mut tmp)
        };
        let hr = match outcome {
            Ok(n) => {
                let _io = self.io_lock.lock().unwrap_or_else(|e| e.into_inner());
                if self.closed.load(Ordering::Acquire) {
                    MF_E_SHUTDOWN
                } else {
                    if n > 0 && self.dest_addr != 0 {
                        // SAFETY: COM `BeginRead` 约定目标缓冲区在 `MFInvokeCallback` 返回前保持有效，
                        // 且此处持 `io_lock` 并确认流未关闭。
                        unsafe {
                            std::ptr::copy_nonoverlapping(
                                tmp.as_ptr(),
                                self.dest_addr as *mut u8,
                                n,
                            );
                        }
                    }
                    let mut pos = self.pos.lock().unwrap_or_else(|e| e.into_inner());
                    if *pos == self.offset {
                        *pos = self.offset.saturating_add(n as u64);
                    }
                    // SAFETY: `result_attrs` 为有效 `IMFAttributes`，写入本次读取字节数。
                    unsafe {
                        let _ = self.result_attrs.SetUINT32(&ATTR_BYTES_READ, n as u32);
                    }
                    S_OK
                }
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => MF_E_SHUTDOWN,
            Err(_) => E_FAIL,
        };
        // SAFETY: `self.result` 为有效的 `IMFAsyncResult`，通知 MF 完成异步读取。
        unsafe {
            let _ = self.result.SetStatus(hr);
        }
        let _ = self.mf.invoke_callback(&self.result);
    }
}

/// 包装 [`MediaByteSource`] 的生产版字节流（用 `Arc<Mutex<u64>>` 与单工作线程共享游标）。
#[implement(IMFByteStream, IMFAttributes)]
pub(crate) struct ManagedByteStream {
    mf: Arc<MfLibrary>,
    source: MediaByteSource,
    attrs: IMFAttributes,
    pos: Arc<Mutex<u64>>,
    probed: AtomicBool,
    closed: Arc<AtomicBool>,
    io_lock: Arc<Mutex<()>>,
    worker_tx: Mutex<Option<Sender<AsyncReadTask>>>,
}

impl ManagedByteStream {
    /// 创建供 `IMFMediaEngineEx::SetSourceFromByteStream` 使用的 COM 字节流。
    pub(crate) fn create(
        mf: Arc<MfLibrary>,
        source: MediaByteSource,
        origin_hint: &str,
    ) -> WinResult<IMFByteStream> {
        let attrs = mf.create_attributes(4)?;
        let meta = source.meta();
        if let Some(mime) = meta.content_type.as_deref() {
            set_attr_string(&attrs, &MF_BYTESTREAM_CONTENT_TYPE, mime);
        }
        if !origin_hint.is_empty() {
            set_attr_string(&attrs, &MF_BYTESTREAM_ORIGIN_NAME, origin_hint);
        }
        let stream = Self {
            mf,
            source,
            attrs,
            pos: Arc::new(Mutex::new(0)),
            probed: AtomicBool::new(false),
            closed: Arc::new(AtomicBool::new(false)),
            io_lock: Arc::new(Mutex::new(())),
            worker_tx: Mutex::new(None),
        };
        Ok(stream.into())
    }

    fn ensure_probed(&self) -> io::Result<()> {
        if self.probed.load(Ordering::Acquire) {
            return Ok(());
        }
        let meta = self.source.probe()?;
        if let Some(mime) = meta.content_type.as_deref() {
            set_attr_string(&self.attrs, &MF_BYTESTREAM_CONTENT_TYPE, mime);
        }
        self.probed.store(true, Ordering::Release);
        Ok(())
    }

    fn dispatch_async(&self, task: AsyncReadTask) -> WinResult<()> {
        let mut guard = self.worker_tx.lock().unwrap_or_else(|e| e.into_inner());
        if guard.is_none() {
            let (tx, rx) = mpsc::channel::<AsyncReadTask>();
            let _ = std::thread::Builder::new()
                .name("verve-mf-stream".into())
                .spawn(move || {
                    // SAFETY: 在异步读取线程初始化 COM MTA，以合法调用 `IMFAsyncResult` / `IMFAttributes`。
                    let com_ok = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok();
                    while let Ok(job) = rx.recv() {
                        job.run();
                    }
                    if com_ok {
                        // SAFETY: 与上面的 `CoInitializeEx` 成对释放。
                        unsafe { CoUninitialize() };
                    }
                });
            *guard = Some(tx);
        }
        guard
            .as_ref()
            .ok_or_else(|| WinError::from(E_FAIL))?
            .send(task)
            .map_err(|_| WinError::from(MF_E_SHUTDOWN))
    }
}

impl Drop for ManagedByteStream {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::Release);
        self.source.cancel();
        let _ = self
            .worker_tx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
    }
}

impl IMFByteStream_Impl for ManagedByteStream_Impl {
    fn GetCapabilities(&self) -> WinResult<u32> {
        if self.closed.load(Ordering::Acquire) {
            return Err(WinError::from(MF_E_SHUTDOWN));
        }
        let _ = self.ensure_probed();
        let meta = self.source.meta();
        let mut caps = MFBYTESTREAM_IS_READABLE | MFBYTESTREAM_DOES_NOT_USE_NETWORK;
        if meta.seekable {
            caps |= MFBYTESTREAM_IS_SEEKABLE;
        }
        Ok(caps)
    }

    fn GetLength(&self) -> WinResult<u64> {
        if self.closed.load(Ordering::Acquire) {
            return Err(WinError::from(MF_E_SHUTDOWN));
        }
        self.ensure_probed().map_err(io_to_win)?;
        self.source
            .meta()
            .total_len
            .ok_or_else(|| WinError::from(MF_E_BYTESTREAM_UNKNOWN_LENGTH))
    }

    fn SetLength(&self, _qwlength: u64) -> WinResult<()> {
        Err(WinError::from(E_NOTIMPL))
    }

    fn GetCurrentPosition(&self) -> WinResult<u64> {
        Ok(*self.pos.lock().unwrap_or_else(|e| e.into_inner()))
    }

    fn SetCurrentPosition(&self, qwposition: u64) -> WinResult<()> {
        *self.pos.lock().unwrap_or_else(|e| e.into_inner()) = qwposition;
        Ok(())
    }

    fn IsEndOfStream(&self) -> WinResult<BOOL> {
        if self.closed.load(Ordering::Acquire) {
            return Ok(TRUE);
        }
        let pos = *self.pos.lock().unwrap_or_else(|e| e.into_inner());
        let eof = self
            .source
            .meta()
            .total_len
            .is_some_and(|total| pos >= total);
        Ok(BOOL::from(eof))
    }

    fn Read(&self, pb: *mut u8, cb: u32, pcbread: *mut u32) -> WinResult<()> {
        if pb.is_null() || pcbread.is_null() {
            return Err(WinError::from(E_POINTER));
        }
        if self.closed.load(Ordering::Acquire) {
            return Err(WinError::from(MF_E_SHUTDOWN));
        }
        let _ = self.ensure_probed();
        let offset = *self.pos.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: `pb` 非空且调用方承诺指向至少 `cb` 字节可写内存；`pcbread` 非空。
        let slice = unsafe { std::slice::from_raw_parts_mut(pb, cb as usize) };
        let n = self.source.read_at(offset, slice).map_err(io_to_win)?;
        *self.pos.lock().unwrap_or_else(|e| e.into_inner()) = offset.saturating_add(n as u64);
        // SAFETY: `pcbread` 已判非空。
        unsafe {
            *pcbread = n as u32;
        }
        Ok(())
    }

    fn BeginRead(
        &self,
        pb: *mut u8,
        cb: u32,
        pcallback: Ref<IMFAsyncCallback>,
        punkstate: Ref<IUnknown>,
    ) -> WinResult<()> {
        if pb.is_null() && cb > 0 {
            return Err(WinError::from(E_POINTER));
        }
        if self.closed.load(Ordering::Acquire) {
            return Err(WinError::from(MF_E_SHUTDOWN));
        }
        let result_attrs = self.mf.create_attributes(1)?;
        let token_obj: IUnknown = result_attrs.cast()?;
        let async_result = self.mf.create_async_result(
            Some(&token_obj),
            pcallback.as_ref(),
            punkstate.as_ref(),
        )?;
        let offset = *self.pos.lock().unwrap_or_else(|e| e.into_inner());
        self.dispatch_async(AsyncReadTask {
            offset,
            dest_addr: pb as usize,
            len: cb as usize,
            result: async_result,
            result_attrs,
            source: self.source.clone(),
            mf: Arc::clone(&self.mf),
            closed: Arc::clone(&self.closed),
            io_lock: Arc::clone(&self.io_lock),
            pos: Arc::clone(&self.pos),
            attrs: self.attrs.clone(),
        })
    }

    fn EndRead(&self, presult: Ref<IMFAsyncResult>) -> WinResult<u32> {
        let Some(res) = presult.as_ref() else {
            return Err(WinError::from(E_POINTER));
        };
        // SAFETY: `res` 为调用方传入的有效 `IMFAsyncResult`。
        unsafe {
            res.GetStatus()?;
            let obj = res.GetObject()?;
            let attrs: IMFAttributes = obj.cast()?;
            attrs.GetUINT32(&ATTR_BYTES_READ)
        }
    }

    fn Write(&self, _pb: *const u8, _cb: u32) -> WinResult<u32> {
        Err(WinError::from(E_NOTIMPL))
    }

    fn BeginWrite(
        &self,
        _pb: *const u8,
        _cb: u32,
        _pcallback: Ref<IMFAsyncCallback>,
        _punkstate: Ref<IUnknown>,
    ) -> WinResult<()> {
        Err(WinError::from(E_NOTIMPL))
    }

    fn EndWrite(&self, _presult: Ref<IMFAsyncResult>) -> WinResult<u32> {
        Err(WinError::from(E_NOTIMPL))
    }

    fn Seek(
        &self,
        seekorigin: MFBYTESTREAM_SEEK_ORIGIN,
        llseekoffset: i64,
        _dwseekflags: u32,
    ) -> WinResult<u64> {
        let mut pos = self.pos.lock().unwrap_or_else(|e| e.into_inner());
        let base = if seekorigin == msoBegin {
            0i128
        } else if seekorigin == msoCurrent {
            i128::from(*pos)
        } else {
            return Err(WinError::from(E_INVALIDARG));
        };
        let target = base + i128::from(llseekoffset);
        if target < 0 {
            return Err(WinError::from(E_INVALIDARG));
        }
        let mut next = target as u64;
        if let Some(total) = self.source.meta().total_len {
            next = next.min(total);
        }
        *pos = next;
        Ok(next)
    }

    fn Flush(&self) -> WinResult<()> {
        Ok(())
    }

    fn Close(&self) -> WinResult<()> {
        let _io = self.io_lock.lock().unwrap_or_else(|e| e.into_inner());
        self.closed.store(true, Ordering::Release);
        self.source.cancel();
        let _ = self
            .worker_tx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        Ok(())
    }
}

/// 将 `IMFAttributes` 全部方法直接委托给内部由 `MFCreateAttributes` 创建的系统属性表。
impl IMFAttributes_Impl for ManagedByteStream_Impl {
    fn GetItem(&self, guidkey: *const GUID, pvalue: *mut PROPVARIANT) -> WinResult<()> {
        // SAFETY: 透传 COM vtable 调用给内部系统 `IMFAttributes`。
        unsafe {
            (Interface::vtable(&self.attrs).GetItem)(self.attrs.as_raw(), guidkey, pvalue).ok()
        }
    }
    fn GetItemType(&self, guidkey: *const GUID) -> WinResult<MF_ATTRIBUTE_TYPE> {
        // SAFETY: 透传给内部系统 `IMFAttributes`。
        unsafe { self.attrs.GetItemType(guidkey) }
    }
    fn CompareItem(&self, guidkey: *const GUID, value: *const PROPVARIANT) -> WinResult<BOOL> {
        // SAFETY: 透传给内部系统 `IMFAttributes`。
        unsafe { self.attrs.CompareItem(guidkey, value) }
    }
    fn Compare(
        &self,
        ptheirs: Ref<IMFAttributes>,
        matchtype: MF_ATTRIBUTES_MATCH_TYPE,
    ) -> WinResult<BOOL> {
        // SAFETY: 透传给内部系统 `IMFAttributes`。
        unsafe { self.attrs.Compare(ptheirs.as_ref(), matchtype) }
    }
    fn GetUINT32(&self, guidkey: *const GUID) -> WinResult<u32> {
        // SAFETY: 透传给内部系统 `IMFAttributes`。
        unsafe { self.attrs.GetUINT32(guidkey) }
    }
    fn GetUINT64(&self, guidkey: *const GUID) -> WinResult<u64> {
        // SAFETY: 透传给内部系统 `IMFAttributes`。
        unsafe { self.attrs.GetUINT64(guidkey) }
    }
    fn GetDouble(&self, guidkey: *const GUID) -> WinResult<f64> {
        // SAFETY: 透传给内部系统 `IMFAttributes`。
        unsafe { self.attrs.GetDouble(guidkey) }
    }
    fn GetGUID(&self, guidkey: *const GUID) -> WinResult<GUID> {
        // SAFETY: 透传给内部系统 `IMFAttributes`。
        unsafe { self.attrs.GetGUID(guidkey) }
    }
    fn GetStringLength(&self, guidkey: *const GUID) -> WinResult<u32> {
        // SAFETY: 透传给内部系统 `IMFAttributes`。
        unsafe { self.attrs.GetStringLength(guidkey) }
    }
    fn GetString(
        &self,
        guidkey: *const GUID,
        pwszvalue: PWSTR,
        cchbufsize: u32,
        pcchlength: *mut u32,
    ) -> WinResult<()> {
        // SAFETY: 透传 COM vtable 调用给内部系统 `IMFAttributes`。
        unsafe {
            (Interface::vtable(&self.attrs).GetString)(
                self.attrs.as_raw(),
                guidkey,
                pwszvalue,
                cchbufsize,
                pcchlength,
            )
            .ok()
        }
    }
    fn GetAllocatedString(
        &self,
        guidkey: *const GUID,
        ppwszvalue: *mut PWSTR,
        pcchlength: *mut u32,
    ) -> WinResult<()> {
        // SAFETY: 透传 COM vtable 调用给内部系统 `IMFAttributes`。
        unsafe {
            (Interface::vtable(&self.attrs).GetAllocatedString)(
                self.attrs.as_raw(),
                guidkey,
                ppwszvalue,
                pcchlength,
            )
            .ok()
        }
    }
    fn GetBlobSize(&self, guidkey: *const GUID) -> WinResult<u32> {
        // SAFETY: 透传给内部系统 `IMFAttributes`。
        unsafe { self.attrs.GetBlobSize(guidkey) }
    }
    fn GetBlob(
        &self,
        guidkey: *const GUID,
        pbuf: *mut u8,
        cbbufsize: u32,
        pcbblobsize: *mut u32,
    ) -> WinResult<()> {
        // SAFETY: 透传 COM vtable 调用给内部系统 `IMFAttributes`。
        unsafe {
            (Interface::vtable(&self.attrs).GetBlob)(
                self.attrs.as_raw(),
                guidkey,
                pbuf,
                cbbufsize,
                pcbblobsize,
            )
            .ok()
        }
    }
    fn GetAllocatedBlob(
        &self,
        guidkey: *const GUID,
        ppbuf: *mut *mut u8,
        pcbsize: *mut u32,
    ) -> WinResult<()> {
        // SAFETY: 透传 COM vtable 调用给内部系统 `IMFAttributes`。
        unsafe {
            (Interface::vtable(&self.attrs).GetAllocatedBlob)(
                self.attrs.as_raw(),
                guidkey,
                ppbuf,
                pcbsize,
            )
            .ok()
        }
    }
    fn GetUnknown(
        &self,
        guidkey: *const GUID,
        riid: *const GUID,
        ppv: *mut *mut c_void,
    ) -> WinResult<()> {
        // SAFETY: 透传 COM vtable 调用给内部系统 `IMFAttributes`。
        unsafe {
            (Interface::vtable(&self.attrs).GetUnknown)(self.attrs.as_raw(), guidkey, riid, ppv)
                .ok()
        }
    }
    fn SetItem(&self, guidkey: *const GUID, value: *const PROPVARIANT) -> WinResult<()> {
        // SAFETY: 透传给内部系统 `IMFAttributes`。
        unsafe { self.attrs.SetItem(guidkey, value) }
    }
    fn DeleteItem(&self, guidkey: *const GUID) -> WinResult<()> {
        // SAFETY: 透传给内部系统 `IMFAttributes`。
        unsafe { self.attrs.DeleteItem(guidkey) }
    }
    fn DeleteAllItems(&self) -> WinResult<()> {
        // SAFETY: 透传给内部系统 `IMFAttributes`。
        unsafe { self.attrs.DeleteAllItems() }
    }
    fn SetUINT32(&self, guidkey: *const GUID, unvalue: u32) -> WinResult<()> {
        // SAFETY: 透传给内部系统 `IMFAttributes`。
        unsafe { self.attrs.SetUINT32(guidkey, unvalue) }
    }
    fn SetUINT64(&self, guidkey: *const GUID, unvalue: u64) -> WinResult<()> {
        // SAFETY: 透传给内部系统 `IMFAttributes`。
        unsafe { self.attrs.SetUINT64(guidkey, unvalue) }
    }
    fn SetDouble(&self, guidkey: *const GUID, fvalue: f64) -> WinResult<()> {
        // SAFETY: 透传给内部系统 `IMFAttributes`。
        unsafe { self.attrs.SetDouble(guidkey, fvalue) }
    }
    fn SetGUID(&self, guidkey: *const GUID, guidvalue: *const GUID) -> WinResult<()> {
        // SAFETY: 透传给内部系统 `IMFAttributes`。
        unsafe { self.attrs.SetGUID(guidkey, guidvalue) }
    }
    fn SetString(&self, guidkey: *const GUID, wszvalue: &PCWSTR) -> WinResult<()> {
        // SAFETY: 透传给内部系统 `IMFAttributes`。
        unsafe { self.attrs.SetString(guidkey, *wszvalue) }
    }
    fn SetBlob(&self, guidkey: *const GUID, pbuf: *const u8, cbbufsize: u32) -> WinResult<()> {
        // SAFETY: 透传 COM vtable 调用给内部系统 `IMFAttributes`。
        unsafe {
            (Interface::vtable(&self.attrs).SetBlob)(self.attrs.as_raw(), guidkey, pbuf, cbbufsize)
                .ok()
        }
    }
    fn SetUnknown(&self, guidkey: *const GUID, punknown: Ref<IUnknown>) -> WinResult<()> {
        // SAFETY: 透传给内部系统 `IMFAttributes`。
        unsafe { self.attrs.SetUnknown(guidkey, punknown.as_ref()) }
    }
    fn LockStore(&self) -> WinResult<()> {
        // SAFETY: 透传给内部系统 `IMFAttributes`。
        unsafe { self.attrs.LockStore() }
    }
    fn UnlockStore(&self) -> WinResult<()> {
        // SAFETY: 透传给内部系统 `IMFAttributes`。
        unsafe { self.attrs.UnlockStore() }
    }
    fn GetCount(&self) -> WinResult<u32> {
        // SAFETY: 透传给内部系统 `IMFAttributes`。
        unsafe { self.attrs.GetCount() }
    }
    fn GetItemByIndex(
        &self,
        unindex: u32,
        pguidkey: *mut GUID,
        pvalue: *mut PROPVARIANT,
    ) -> WinResult<()> {
        // SAFETY: 透传 COM vtable 调用给内部系统 `IMFAttributes`。
        unsafe {
            (Interface::vtable(&self.attrs).GetItemByIndex)(
                self.attrs.as_raw(),
                unindex,
                pguidkey,
                pvalue,
            )
            .ok()
        }
    }
    fn CopyAllItems(&self, pdest: Ref<IMFAttributes>) -> WinResult<()> {
        // SAFETY: 透传给内部系统 `IMFAttributes`。
        unsafe { self.attrs.CopyAllItems(pdest.as_ref()) }
    }
}

fn set_attr_string(attrs: &IMFAttributes, key: &GUID, value: &str) {
    let wide = HSTRING::from(value);
    // SAFETY: `wide` 为有效的 NUL 结尾 UTF-16 字符串。
    unsafe {
        let _ = attrs.SetString(key, &wide);
    }
}

fn io_to_win(err: io::Error) -> WinError {
    if err.kind() == io::ErrorKind::Interrupted {
        WinError::from(MF_E_SHUTDOWN)
    } else {
        WinError::from(E_FAIL)
    }
}
