//! Cross-platform shared GPU surface descriptors and OS handle transfer for zero-copy
//! `<video>` and WebGL/WebGPU `<canvas>` pass-through between sandboxed renderers and the host.
//!
//! Platform mechanisms:
//! - **Windows**: Unnamed DXGI NT shared handles (`ID3D11Texture2D` / `ID3D12Resource` + `ready`
//!   and `release` `ID3D11Fence`/`ID3D12Fence` NT handles), duplicated out of the child process
//!   by the privileged host via `DuplicateHandle`.
//! - **macOS**: Kernel-backed `IOSurface` objects (`IOSurfaceCreate` / `IOSurfaceLookup`),
//!   validated against expected dimensions and pixel format on import and wrapped zero-copy into
//!   Metal `MTLTexture`s on the host compositor.
//! - **Linux**: Validated DRM DMA-BUF descriptor contract (`fourcc`, explicit DRM modifier,
//!   stride/offset) for Vulkan/VA-API producers.

use std::io;

use serde::{Deserialize, Serialize};

/// Maximum dimension allowed for any cross-process shared GPU surface.
pub const MAX_SHARED_SURFACE_SIDE: u32 = 16_384;
/// Maximum total pixel count allowed for a single cross-process shared GPU surface (64M px).
pub const MAX_SHARED_SURFACE_PIXELS: u64 = 64 * 1024 * 1024;
/// Maximum number of concurrent live GPU surfaces per renderer process.
pub const MAX_LIVE_SURFACES_PER_TAB: usize = 32;

/// Pixel format carried by a cross-process shared GPU surface.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SharedSurfaceFormat {
    Bgra8,
    Rgba8,
    Nv12,
}

/// Producer role for a cross-process shared GPU surface.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SharedSurfaceKind {
    Video,
    GpuCanvas,
}

/// Serializable OS surface descriptor sent from a renderer subprocess to the host compositor.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SharedSurfaceDescriptor {
    #[cfg(windows)]
    Dxgi {
        texture_handle: usize,
        ready_handle: usize,
        release_handle: usize,
        ready_value: u64,
        release_value: u64,
        width: u32,
        height: u32,
        format: SharedSurfaceFormat,
        bt601: bool,
    },
    #[cfg(target_os = "macos")]
    IoSurface {
        surface_id: u32,
        width: u32,
        height: u32,
        format: SharedSurfaceFormat,
        bt601: bool,
    },
    #[cfg(target_os = "linux")]
    Dmabuf {
        width: u32,
        height: u32,
        fourcc: u32,
        modifier: u64,
        stride: u32,
        offset: u32,
        bt601: bool,
    },
}

impl SharedSurfaceDescriptor {
    pub fn dimensions(&self) -> (u32, u32) {
        match *self {
            #[cfg(windows)]
            Self::Dxgi { width, height, .. } => (width, height),
            #[cfg(target_os = "macos")]
            Self::IoSurface { width, height, .. } => (width, height),
            #[cfg(target_os = "linux")]
            Self::Dmabuf { width, height, .. } => (width, height),
        }
    }

    pub fn validate(&self) -> io::Result<()> {
        let (width, height, nv12) = match *self {
            #[cfg(windows)]
            Self::Dxgi {
                texture_handle,
                ready_handle,
                release_handle,
                ready_value,
                release_value,
                width,
                height,
                format,
                ..
            } => {
                if [texture_handle, ready_handle, release_handle]
                    .iter()
                    .any(|&h| h == 0 || h > isize::MAX as usize)
                    || texture_handle == ready_handle
                    || texture_handle == release_handle
                    || ready_handle == release_handle
                {
                    return Err(invalid("invalid DXGI shared handles"));
                }
                if ready_value == 0
                    || ready_value == u64::MAX
                    || release_value == u64::MAX
                    || format == SharedSurfaceFormat::Rgba8
                {
                    return Err(invalid("invalid DXGI fence or texture format"));
                }
                (width, height, format == SharedSurfaceFormat::Nv12)
            }
            #[cfg(target_os = "macos")]
            Self::IoSurface {
                surface_id,
                width,
                height,
                format,
                ..
            } => {
                if surface_id == 0 {
                    return Err(invalid("zero IOSurface ID"));
                }
                (width, height, format == SharedSurfaceFormat::Nv12)
            }
            #[cfg(target_os = "linux")]
            Self::Dmabuf {
                width,
                height,
                fourcc,
                modifier,
                stride,
                ..
            } => {
                const DRM_FORMAT_MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;
                const DRM_FORMAT_NV12: u32 = u32::from_le_bytes(*b"NV12");
                if fourcc == 0 || modifier == DRM_FORMAT_MOD_INVALID || stride == 0 {
                    return Err(invalid("invalid DMA-BUF descriptor"));
                }
                (width, height, fourcc == DRM_FORMAT_NV12)
            }
        };
        validate_surface_dimensions(width, height, nv12)
    }
}

/// Validates cross-process GPU surface dimensions against browser safety ceilings.
pub fn validate_surface_dimensions(width: u32, height: u32, biplanar: bool) -> io::Result<()> {
    if width == 0
        || height == 0
        || width > MAX_SHARED_SURFACE_SIDE
        || height > MAX_SHARED_SURFACE_SIDE
        || u64::from(width) * u64::from(height) > MAX_SHARED_SURFACE_PIXELS
    {
        return Err(invalid("invalid shared surface dimensions"));
    }
    if biplanar && (width & 1 != 0 || height & 1 != 0) {
        return Err(invalid("biplanar shared surface requires even dimensions"));
    }
    Ok(())
}

/// Out-of-band surface updates pushed from a renderer process to the host compositor.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum LiveSurfaceEvent {
    Present {
        node: u32,
        seq: u64,
        kind: SharedSurfaceKind,
        desc: SharedSurfaceDescriptor,
    },
    Remove {
        node: u32,
    },
}

/// Host-to-renderer control messages managing shared GPU surface leases and sizing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum LiveSurfaceControl {
    /// Host finished importing/presenting `(node, seq)` and released its lease.
    Release {
        node: u32,
        seq: u64,
        /// Windows 上最后一次绘制的 GPU 完成值，MAX 表示资源必须退役。
        release_value: u64,
    },
    /// Host compositor reported the quantized physical display size of `node`.
    DisplaySize { node: u32, width: u32, height: u32 },
    /// Host GPU import failed for `node`; renderer should disable direct surfaces for it.
    Disable { node: u32 },
}

fn invalid(msg: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg)
}

#[cfg(windows)]
pub mod windows {
    use std::io;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::process::Child;
    use std::ptr;

    use windows_sys::Win32::Foundation::{DUPLICATE_SAME_ACCESS, DuplicateHandle};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    use super::invalid;

    /// Host-owned DXGI texture and synchronization fence handles duplicated from a child process.
    pub struct ImportedDxgiHandles {
        pub texture: OwnedHandle,
        pub ready: OwnedHandle,
        pub release: OwnedHandle,
    }

    fn dup_one(child: &Child, raw: usize) -> io::Result<OwnedHandle> {
        if raw == 0 {
            return Err(invalid("null child DXGI handle"));
        }
        let mut target = ptr::null_mut();
        // SAFETY: `child.as_raw_handle()` is a live process handle owned by the host;
        // `DuplicateHandle` creates a new host-owned handle or returns 0 on error.
        let ok = unsafe {
            DuplicateHandle(
                child.as_raw_handle(),
                raw as *mut core::ffi::c_void,
                GetCurrentProcess(),
                &mut target,
                0,
                0,
                DUPLICATE_SAME_ACCESS,
            )
        };
        if ok == 0 || target.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `target` is a newly created host handle exclusively owned here.
        Ok(unsafe { OwnedHandle::from_raw_handle(target) })
    }

    /// Duplicates the 3 DXGI NT shared handles (`texture`, `ready` fence, `release` fence)
    /// from `child` into the host process. Partial failures automatically close prior handles.
    pub fn duplicate_dxgi_from_child(
        child: &Child,
        texture: usize,
        ready: usize,
        release: usize,
    ) -> io::Result<ImportedDxgiHandles> {
        let texture = dup_one(child, texture)?;
        let ready = dup_one(child, ready)?;
        let release = dup_one(child, release)?;
        Ok(ImportedDxgiHandles {
            texture,
            ready,
            release,
        })
    }
}

#[cfg(target_os = "macos")]
pub mod macos {
    use std::ffi::c_void;
    use std::io;
    use std::ptr;
    use std::sync::Arc;

    use super::{SharedSurfaceFormat, invalid, validate_surface_dimensions};

    type CFTypeRef = *const c_void;
    type CFAllocatorRef = *const c_void;
    type CFDictionaryRef = *const c_void;
    type CFStringRef = *const c_void;
    type CFNumberRef = *const c_void;
    type CFBooleanRef = *const c_void;
    type IOSurfaceRef = *const c_void;

    const K_CF_NUMBER_SINT32_TYPE: isize = 3;
    const K_IO_SURFACE_LOCK_READ_ONLY: u32 = 0x1;

    const FOURCC_BGRA: u32 = u32::from_be_bytes(*b"BGRA");
    const FOURCC_RGBA: u32 = u32::from_be_bytes(*b"RGBA");

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        static kCFTypeDictionaryKeyCallBacks: c_void;
        static kCFTypeDictionaryValueCallBacks: c_void;
        static kCFBooleanTrue: CFBooleanRef;
        fn CFNumberCreate(
            allocator: CFAllocatorRef,
            the_type: isize,
            value_ptr: *const c_void,
        ) -> CFNumberRef;
        fn CFDictionaryCreate(
            allocator: CFAllocatorRef,
            keys: *const CFTypeRef,
            values: *const CFTypeRef,
            num_values: isize,
            key_callbacks: *const c_void,
            value_callbacks: *const c_void,
        ) -> CFDictionaryRef;
        fn CFRelease(cf: CFTypeRef);
    }

    #[link(name = "IOSurface", kind = "framework")]
    unsafe extern "C" {
        static kIOSurfaceWidth: CFStringRef;
        static kIOSurfaceHeight: CFStringRef;
        static kIOSurfaceBytesPerElement: CFStringRef;
        static kIOSurfaceBytesPerRow: CFStringRef;
        static kIOSurfacePixelFormat: CFStringRef;
        static kIOSurfaceIsGlobal: CFStringRef;

        fn IOSurfaceCreate(properties: CFDictionaryRef) -> IOSurfaceRef;
        fn IOSurfaceLookup(csid: u32) -> IOSurfaceRef;
        fn IOSurfaceGetID(buffer: IOSurfaceRef) -> u32;
        fn IOSurfaceGetWidth(buffer: IOSurfaceRef) -> usize;
        fn IOSurfaceGetHeight(buffer: IOSurfaceRef) -> usize;
        fn IOSurfaceGetBytesPerRow(buffer: IOSurfaceRef) -> usize;
        fn IOSurfaceGetPixelFormat(buffer: IOSurfaceRef) -> u32;
        fn IOSurfaceGetBaseAddress(buffer: IOSurfaceRef) -> *mut c_void;
        fn IOSurfaceLock(buffer: IOSurfaceRef, options: u32, seed: *mut u32) -> i32;
        fn IOSurfaceUnlock(buffer: IOSurfaceRef, options: u32, seed: *mut u32) -> i32;
    }

    fn fourcc(format: SharedSurfaceFormat) -> io::Result<u32> {
        match format {
            SharedSurfaceFormat::Bgra8 => Ok(FOURCC_BGRA),
            SharedSurfaceFormat::Rgba8 => Ok(FOURCC_RGBA),
            SharedSurfaceFormat::Nv12 => Err(invalid("NV12 IOSurface creation is not supported")),
        }
    }

    struct CfOwned(CFTypeRef);

    impl Drop for CfOwned {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` was created under CoreFoundation's Create Rule (`+1` retain).
                unsafe { CFRelease(self.0) };
            }
        }
    }

    fn cf_i32(value: i32) -> io::Result<CfOwned> {
        // SAFETY: `value` lives across `CFNumberCreate`, which copies the scalar value.
        let num = unsafe {
            CFNumberCreate(
                ptr::null(),
                K_CF_NUMBER_SINT32_TYPE,
                ptr::from_ref(&value).cast(),
            )
        };
        if num.is_null() {
            return Err(io::Error::other("CFNumberCreate failed"));
        }
        Ok(CfOwned(num))
    }

    /// Retained, cross-process shareable Apple `IOSurface`.
    pub struct OwnedIoSurface {
        raw: IOSurfaceRef,
        id: u32,
        width: u32,
        height: u32,
        bytes_per_row: usize,
        format: SharedSurfaceFormat,
    }

    // SAFETY: CoreFoundation retain/release and `IOSurfaceLock`/`IOSurfaceUnlock` are thread-safe.
    unsafe impl Send for OwnedIoSurface {}
    // SAFETY: Shared references only read immutable metadata or acquire `IOSurfaceLock`.
    unsafe impl Sync for OwnedIoSurface {}

    impl std::fmt::Debug for OwnedIoSurface {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("OwnedIoSurface")
                .field("id", &self.id)
                .field("size", &(self.width, self.height))
                .field("bytes_per_row", &self.bytes_per_row)
                .field("format", &self.format)
                .finish()
        }
    }

    impl OwnedIoSurface {
        /// Allocates a new kernel-backed global `IOSurface` suitable for Metal zero-copy import.
        pub fn create(width: u32, height: u32, format: SharedSurfaceFormat) -> io::Result<Self> {
            validate_surface_dimensions(width, height, format == SharedSurfaceFormat::Nv12)?;
            let pixel_format = fourcc(format)?;
            let bytes_per_row = ((width as usize)
                .checked_mul(4)
                .ok_or_else(|| invalid("IOSurface stride overflow"))?
                + 15)
                & !15;
            let w_i32 = i32::try_from(width).map_err(|_| invalid("IOSurface width overflow"))?;
            let h_i32 = i32::try_from(height).map_err(|_| invalid("IOSurface height overflow"))?;
            let bpr_i32 =
                i32::try_from(bytes_per_row).map_err(|_| invalid("IOSurface stride overflow"))?;

            let v_w = cf_i32(w_i32)?;
            let v_h = cf_i32(h_i32)?;
            let v_bpe = cf_i32(4)?;
            let v_bpr = cf_i32(bpr_i32)?;
            let v_fmt = cf_i32(pixel_format as i32)?;

            // SAFETY: Static CoreFoundation/IOSurface keys and valid `+1` CFNumber/CFBoolean values.
            let dict = unsafe {
                let keys = [
                    kIOSurfaceWidth,
                    kIOSurfaceHeight,
                    kIOSurfaceBytesPerElement,
                    kIOSurfaceBytesPerRow,
                    kIOSurfacePixelFormat,
                    kIOSurfaceIsGlobal,
                ];
                let values = [v_w.0, v_h.0, v_bpe.0, v_bpr.0, v_fmt.0, kCFBooleanTrue];
                CFDictionaryCreate(
                    ptr::null(),
                    keys.as_ptr(),
                    values.as_ptr(),
                    keys.len() as isize,
                    ptr::from_ref(&kCFTypeDictionaryKeyCallBacks),
                    ptr::from_ref(&kCFTypeDictionaryValueCallBacks),
                )
            };
            if dict.is_null() {
                return Err(io::Error::other("CFDictionaryCreate failed"));
            }
            let _dict = CfOwned(dict);
            // SAFETY: `_dict` is a valid properties dictionary matching IOSurface expectations.
            let raw = unsafe { IOSurfaceCreate(dict) };
            if raw.is_null() {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "IOSurfaceCreate unavailable in current environment",
                ));
            }
            // SAFETY: `raw` is a valid newly created `+1` IOSurfaceRef.
            let (id, actual_bpr) = unsafe { (IOSurfaceGetID(raw), IOSurfaceGetBytesPerRow(raw)) };
            if id == 0 || actual_bpr < (width as usize) * 4 {
                // SAFETY: Release invalid surface before returning error.
                unsafe { CFRelease(raw) };
                return Err(io::Error::other("IOSurfaceCreate returned invalid surface"));
            }
            Ok(Self {
                raw,
                id,
                width,
                height,
                bytes_per_row: actual_bpr,
                format,
            })
        }

        /// Looks up an existing cross-process `IOSurface` by ID and strictly verifies that its
        /// kernel dimensions and pixel format match the untrusted wire descriptor.
        pub fn lookup(
            id: u32,
            expected_width: u32,
            expected_height: u32,
            expected_format: SharedSurfaceFormat,
        ) -> io::Result<Self> {
            if id == 0 {
                return Err(invalid("zero IOSurface ID"));
            }
            validate_surface_dimensions(
                expected_width,
                expected_height,
                expected_format == SharedSurfaceFormat::Nv12,
            )?;
            let expected_fourcc = fourcc(expected_format)?;
            // SAFETY: `IOSurfaceLookup` returns a `+1` retained surface or null.
            let raw = unsafe { IOSurfaceLookup(id) };
            if raw.is_null() {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "IOSurfaceLookup returned null",
                ));
            }
            // SAFETY: `raw` is a live retained IOSurfaceRef.
            let (actual_w, actual_h, actual_bpr, actual_fmt) = unsafe {
                (
                    IOSurfaceGetWidth(raw),
                    IOSurfaceGetHeight(raw),
                    IOSurfaceGetBytesPerRow(raw),
                    IOSurfaceGetPixelFormat(raw),
                )
            };
            if actual_w != expected_width as usize
                || actual_h != expected_height as usize
                || actual_fmt != expected_fourcc
                || actual_bpr < actual_w.saturating_mul(4)
            {
                // SAFETY: Release mismatched surface before failing closed.
                unsafe { CFRelease(raw) };
                return Err(invalid("IOSurface metadata mismatch"));
            }
            Ok(Self {
                raw,
                id,
                width: expected_width,
                height: expected_height,
                bytes_per_row: actual_bpr,
                format: expected_format,
            })
        }

        pub fn id(&self) -> u32 {
            self.id
        }

        pub fn width(&self) -> u32 {
            self.width
        }

        pub fn height(&self) -> u32 {
            self.height
        }

        pub fn bytes_per_row(&self) -> usize {
            self.bytes_per_row
        }

        pub fn format(&self) -> SharedSurfaceFormat {
            self.format
        }

        /// Raw `IOSurfaceRef` pointer valid for the lifetime of `self` (for zero-copy Metal /
        /// CoreVideo wrapping on the host).
        pub fn raw_ptr(&self) -> *mut c_void {
            self.raw.cast_mut()
        }

        /// Locks the `IOSurface` for writing and passes its strided byte slice + `bytes_per_row`
        /// to `write`.
        pub fn write_strided<R>(&self, write: impl FnOnce(&mut [u8], usize) -> R) -> io::Result<R> {
            let mut seed = 0u32;
            // SAFETY: `self.raw` is a valid retained IOSurfaceRef.
            let kr = unsafe { IOSurfaceLock(self.raw, 0, &mut seed) };
            if kr != 0 {
                return Err(io::Error::other(format!("IOSurfaceLock failed ({kr})")));
            }
            // SAFETY: Locked surface base address is valid for `bytes_per_row * height` bytes until unlock.
            let base = unsafe { IOSurfaceGetBaseAddress(self.raw) };
            let total = self.bytes_per_row.saturating_mul(self.height as usize);
            let result = if base.is_null() || total == 0 {
                Err(io::Error::other("IOSurface base address unavailable"))
            } else {
                // SAFETY: Exclusive write lock held; slice does not escape `write`.
                let slice = unsafe { std::slice::from_raw_parts_mut(base.cast::<u8>(), total) };
                Ok(write(slice, self.bytes_per_row))
            };
            // SAFETY: Always pair a successful `IOSurfaceLock` with `IOSurfaceUnlock`.
            unsafe { IOSurfaceUnlock(self.raw, 0, &mut seed) };
            result
        }

        /// Copies tightly-packed BGRA8 pixels out of the surface (fallback for software capture).
        pub fn read_packed_bgra(&self) -> io::Result<Vec<u8>> {
            let mut seed = 0u32;
            // SAFETY: `self.raw` is a valid retained IOSurfaceRef.
            let kr = unsafe { IOSurfaceLock(self.raw, K_IO_SURFACE_LOCK_READ_ONLY, &mut seed) };
            if kr != 0 {
                return Err(io::Error::other(format!("IOSurfaceLock(RO) failed ({kr})")));
            }
            // SAFETY: Locked read-only surface base address is valid until unlock.
            let base = unsafe { IOSurfaceGetBaseAddress(self.raw) };
            let row_bytes = (self.width as usize) * 4;
            let total = self.bytes_per_row.saturating_mul(self.height as usize);
            let out = if base.is_null() || total < row_bytes.saturating_mul(self.height as usize) {
                Err(io::Error::other("IOSurface base address unavailable"))
            } else {
                // SAFETY: Read-only lock held for `total` bytes.
                let src = unsafe { std::slice::from_raw_parts(base.cast::<u8>(), total) };
                let mut packed = Vec::with_capacity(row_bytes * self.height as usize);
                for y in 0..self.height as usize {
                    let start = y * self.bytes_per_row;
                    let row = &src[start..start + row_bytes];
                    if self.format == SharedSurfaceFormat::Bgra8 {
                        packed.extend_from_slice(row);
                    } else {
                        for px in row.as_chunks::<4>().0 {
                            packed.extend_from_slice(&[px[2], px[1], px[0], px[3]]);
                        }
                    }
                }
                Ok(packed)
            };
            // SAFETY: Always pair `IOSurfaceLock` with `IOSurfaceUnlock` using identical options.
            unsafe { IOSurfaceUnlock(self.raw, K_IO_SURFACE_LOCK_READ_ONLY, &mut seed) };
            out
        }
    }

    impl Drop for OwnedIoSurface {
        fn drop(&mut self) {
            if !self.raw.is_null() {
                // SAFETY: `self.raw` holds a `+1` CoreFoundation retain.
                unsafe { CFRelease(self.raw) };
                self.raw = ptr::null();
            }
        }
    }

    /// Triple-buffered `IOSurface` ring pool preventing producers from overwriting a surface while
    /// the host Metal compositor is still sampling it.
    #[derive(Default)]
    pub struct IoSurfaceRing {
        slots: Vec<Arc<OwnedIoSurface>>,
        key: Option<(u32, u32, SharedSurfaceFormat)>,
    }

    impl IoSurfaceRing {
        const MAX_SLOTS: usize = 3;

        /// Acquires an idle `IOSurface` (`Arc::strong_count == 1`) of `(width, height, format)`,
        /// allocating up to 3 pooled slots before falling back cleanly.
        pub fn acquire(
            &mut self,
            width: u32,
            height: u32,
            format: SharedSurfaceFormat,
        ) -> io::Result<Arc<OwnedIoSurface>> {
            let key = Some((width, height, format));
            if self.key != key {
                self.slots.clear();
                self.key = key;
            }
            if let Some(slot) = self.slots.iter().find(|s| Arc::strong_count(s) == 1) {
                return Ok(Arc::clone(slot));
            }
            if self.slots.len() < Self::MAX_SLOTS {
                let fresh = Arc::new(OwnedIoSurface::create(width, height, format)?);
                self.slots.push(Arc::clone(&fresh));
                return Ok(fresh);
            }
            // All 3 slots currently leased by host — allocate a transient surface so rendering
            // never stalls or mutates an in-flight host frame.
            Ok(Arc::new(OwnedIoSurface::create(width, height, format)?))
        }

        pub fn clear(&mut self) {
            self.slots.clear();
            self.key = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dimension_validator_rejects_invalid_and_odd_biplanar_sizes() {
        assert!(validate_surface_dimensions(1920, 1080, true).is_ok());
        assert!(validate_surface_dimensions(1920, 1080, false).is_ok());
        assert!(validate_surface_dimensions(0, 100, false).is_err());
        assert!(validate_surface_dimensions(100, 0, false).is_err());
        assert!(validate_surface_dimensions(MAX_SHARED_SURFACE_SIDE + 1, 16, false).is_err());
        assert!(validate_surface_dimensions(16384, 16384, false).is_err());
        assert!(validate_surface_dimensions(101, 100, true).is_err());
        assert!(validate_surface_dimensions(100, 101, true).is_err());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn iosurface_create_lookup_roundtrip_and_mismatch_rejection() {
        use macos::{IoSurfaceRing, OwnedIoSurface};

        let mut ring = IoSurfaceRing::default();
        let surf = match ring.acquire(64, 32, SharedSurfaceFormat::Bgra8) {
            Ok(surf) => surf,
            Err(err) if err.kind() == io::ErrorKind::Unsupported => {
                // Outer macOS sandboxes without `IOSurfaceRootUserClient` IOKit access deny
                // `IOSurfaceCreate`; ensure descriptor validation and null lookup still fail closed.
                assert!(OwnedIoSurface::lookup(0, 64, 32, SharedSurfaceFormat::Bgra8).is_err());
                assert!(
                    SharedSurfaceDescriptor::IoSurface {
                        surface_id: 0,
                        width: 64,
                        height: 32,
                        format: SharedSurfaceFormat::Bgra8,
                        bt601: false,
                    }
                    .validate()
                    .is_err()
                );
                return;
            }
            Err(err) => panic!("unexpected IOSurface error: {err}"),
        };
        assert_ne!(surf.id(), 0);
        assert_eq!((surf.width(), surf.height()), (64, 32));
        assert!(surf.bytes_per_row() >= 64 * 4);

        let desc = SharedSurfaceDescriptor::IoSurface {
            surface_id: surf.id(),
            width: 64,
            height: 32,
            format: SharedSurfaceFormat::Bgra8,
            bt601: false,
        };
        assert!(desc.validate().is_ok());

        // Write recognizable BGRA pattern into the producer IOSurface.
        surf.write_strided(|buf, stride| {
            for y in 0..32usize {
                for x in 0..64usize {
                    let off = y * stride + x * 4;
                    buf[off..off + 4].copy_from_slice(&[x as u8, y as u8, 0xab, 0xff]);
                }
            }
        })
        .expect("write IOSurface");

        // Host looks up the exact same kernel surface by ID and verifies pixel content.
        let imported = OwnedIoSurface::lookup(surf.id(), 64, 32, SharedSurfaceFormat::Bgra8)
            .expect("lookup IOSurface");
        let pixels = imported.read_packed_bgra().expect("read IOSurface");
        assert_eq!(pixels.len(), 64 * 32 * 4);
        assert_eq!(&pixels[0..4], &[0, 0, 0xab, 0xff]);
        let corner = (31 * 64 + 63) * 4;
        assert_eq!(&pixels[corner..corner + 4], &[63, 31, 0xab, 0xff]);

        // Mismatched dimensions or format must fail closed.
        assert!(OwnedIoSurface::lookup(surf.id(), 65, 32, SharedSurfaceFormat::Bgra8).is_err());
        assert!(OwnedIoSurface::lookup(surf.id(), 64, 32, SharedSurfaceFormat::Rgba8).is_err());
        assert!(OwnedIoSurface::lookup(0, 64, 32, SharedSurfaceFormat::Bgra8).is_err());

        // While `surf` is leased (strong_count == 2), acquiring gives a second distinct slot.
        let second = ring
            .acquire(64, 32, SharedSurfaceFormat::Bgra8)
            .expect("second slot");
        assert_ne!(surf.id(), second.id());
        let first_id = surf.id();
        drop(surf);
        let reused = ring
            .acquire(64, 32, SharedSurfaceFormat::Bgra8)
            .expect("reused slot");
        assert_eq!(reused.id(), first_id);
    }

    #[cfg(windows)]
    #[test]
    fn dxgi_rejects_invalid_fence_values_formats_and_aliases() {
        let descriptor =
            |texture_handle, ready_value, release_value, format| SharedSurfaceDescriptor::Dxgi {
                texture_handle,
                ready_handle: 8,
                release_handle: 12,
                ready_value,
                release_value,
                width: 128,
                height: 64,
                format,
                bt601: false,
            };
        use SharedSurfaceFormat::{Bgra8, Nv12, Rgba8};
        assert!(descriptor(4, 1, 0, Nv12).validate().is_ok());
        assert!(descriptor(4, 2, 7, Bgra8).validate().is_ok());
        for raw in [0, 8, 12, usize::MAX] {
            assert!(descriptor(raw, 1, 0, Nv12).validate().is_err());
        }
        for bad in [
            descriptor(4, 0, 0, Bgra8),
            descriptor(4, u64::MAX, 0, Nv12),
            descriptor(4, 1, u64::MAX, Nv12),
            descriptor(4, 1, 0, Rgba8),
        ] {
            assert!(bad.validate().is_err());
        }
    }
}
