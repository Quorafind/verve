//! DirectWrite family-name existence check without triggering system font collection refreshes.
//!
//! `gpui_windows`'s `DirectWriteTextSystem::select_and_cache_font` calls
//! `GetSystemFontCollection(false, &mut coll, /* checkForUpdates = */ true)` on every missing font
//! family and does not cache negative lookups. Probing a CSS `font-family` stack containing
//! several macOS/Linux names (e.g. `-apple-system`, `BlinkMacSystemFont`, `Roboto`, `Inter`)
//! through `TextSystem::resolve_font` therefore refreshes the system font collection dozens of
//! times during the first text layout (~80 ms on Obsidian start-up).
//!
//! This module acquires an isolated DirectWrite `IDWriteFontSet` once with
//! `checkForUpdates = FALSE` and answers `has_family` via `IDWriteFontSet::GetMatchingFonts` — the
//! exact same DirectWrite matching query `gpui_windows` runs (supporting all locales and
//! typographic subfamily names), without touching GPUI's shared `IDWriteFactory` or forcing a
//! system font cache refresh.

use std::ffi::c_void;

use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryA};
use windows_sys::core::GUID;

// `DWRITE_FACTORY_TYPE_ISOLATED` keeps our read-only probes decoupled from `gpui_windows`'s
// `DWRITE_FACTORY_TYPE_SHARED` factory (sharing the factory across concurrent font-fallback
// builders and `GetSystemFontCollection` calls causes non-deterministic fallback glyph selection).
const DWRITE_FACTORY_TYPE_ISOLATED: u32 = 1;
const DWRITE_FONT_WEIGHT_NORMAL: u32 = 400;
const DWRITE_FONT_STRETCH_NORMAL: u32 = 5;
const DWRITE_FONT_STYLE_NORMAL: u32 = 0;

// `IDWriteFactory`: {b859ee5a-d838-4b5b-a2e8-1adc7d93db48}
const IID_IDWRITE_FACTORY: GUID = GUID {
    data1: 0xb859_ee5a,
    data2: 0xd838,
    data3: 0x4b5b,
    data4: [0xa2, 0xe8, 0x1a, 0xdc, 0x7d, 0x93, 0xdb, 0x48],
};

// `IDWriteFontCollection1`: {53585141-d9f8-4095-8321-d73cf6bd116c}
const IID_IDWRITE_FONT_COLLECTION1: GUID = GUID {
    data1: 0x5358_5141,
    data2: 0xd9f8,
    data3: 0x4095,
    data4: [0x83, 0x21, 0xd7, 0x3c, 0xf6, 0xbd, 0x11, 0x6c],
};

type DWriteCreateFactory = unsafe extern "system" fn(u32, *const GUID, *mut *mut c_void) -> i32;
type QueryInterface = unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> i32;
type Release = unsafe extern "system" fn(*mut c_void) -> u32;
type GetSystemFontCollection = unsafe extern "system" fn(*mut c_void, *mut *mut c_void, i32) -> i32;
type GetFontSet = unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> i32;
type GetFontCount = unsafe extern "system" fn(*mut c_void) -> u32;
type GetMatchingFonts =
    unsafe extern "system" fn(*mut c_void, *const u16, u32, u32, u32, *mut *mut c_void) -> i32;

/// An owned COM interface pointer released on drop.
struct ComPtr(*mut c_void);

impl ComPtr {
    fn from_raw(ptr: *mut c_void) -> Option<Self> {
        (!ptr.is_null()).then_some(Self(ptr))
    }

    /// Reads the function pointer at `slot` of this COM object's vtable.
    ///
    /// # Safety
    /// `slot` must be a valid method index for the COM interface held by `self`.
    unsafe fn slot(&self, slot: usize) -> *const c_void {
        // SAFETY: `self.0` is a live COM object whose first pointer word is its vtable, and the
        // caller guarantees `slot` is in bounds for the interface.
        unsafe {
            let vtable = *(self.0 as *const *const *const c_void);
            *vtable.add(slot)
        }
    }
}

impl Drop for ComPtr {
    fn drop(&mut self) {
        // SAFETY: `IUnknown::Release` is always vtable slot 2 on every COM interface.
        unsafe {
            let release: Release = std::mem::transmute(self.slot(2));
            release(self.0);
        }
    }
}

/// An isolated DirectWrite system `IDWriteFontSet`, held read-only for fast family existence checks.
pub(crate) struct SystemFontSet(ComPtr);

// SAFETY: `IDWriteFontSet` is an immutable, thread-safe COM object per Microsoft's DirectWrite
// specification (matching `windows::Win32::Graphics::DirectWrite::IDWriteFontSet`).
unsafe impl Send for SystemFontSet {}

impl SystemFontSet {
    /// Opens an isolated DirectWrite system font set without requesting a font-cache update.
    pub(crate) fn open() -> Option<Self> {
        // SAFETY: `dwrite.dll` and `DWriteCreateFactory` are standard Windows DirectWrite APIs;
        // every returned COM pointer is checked for `hr >= 0` and non-null before wrapping in
        // `ComPtr` (which releases it on drop).
        unsafe {
            let lib = LoadLibraryA(c"dwrite.dll".as_ptr().cast());
            if lib.is_null() {
                return None;
            }
            let proc = GetProcAddress(lib, c"DWriteCreateFactory".as_ptr().cast())?;
            let create: DWriteCreateFactory = std::mem::transmute(proc);
            let mut raw_factory = std::ptr::null_mut();
            if create(
                DWRITE_FACTORY_TYPE_ISOLATED,
                &IID_IDWRITE_FACTORY,
                &mut raw_factory,
            ) < 0
            {
                return None;
            }
            let factory = ComPtr::from_raw(raw_factory)?;

            // `IDWriteFactory::GetSystemFontCollection` is slot 3 (`IUnknown` 0..=2).
            let get_collection: GetSystemFontCollection = std::mem::transmute(factory.slot(3));
            let mut raw_coll = std::ptr::null_mut();
            if get_collection(factory.0, &mut raw_coll, 0) < 0 {
                return None;
            }
            let coll = ComPtr::from_raw(raw_coll)?;

            // `IUnknown::QueryInterface` is slot 0.
            let qi: QueryInterface = std::mem::transmute(coll.slot(0));
            let mut raw_coll1 = std::ptr::null_mut();
            if qi(coll.0, &IID_IDWRITE_FONT_COLLECTION1, &mut raw_coll1) < 0 {
                return None;
            }
            let coll1 = ComPtr::from_raw(raw_coll1)?;

            // `IDWriteFontCollection1::GetFontSet` is slot 7 (`IUnknown` 0..=2,
            // `IDWriteFontCollection` 3..=6).
            let get_font_set: GetFontSet = std::mem::transmute(coll1.slot(7));
            let mut raw_set = std::ptr::null_mut();
            if get_font_set(coll1.0, &mut raw_set) < 0 {
                return None;
            }
            Some(Self(ComPtr::from_raw(raw_set)?))
        }
    }

    /// Whether the system font set contains at least one face matching `family`.
    pub(crate) fn has_family(&self, family: &str) -> bool {
        let mapped = gpui::font_name_with_fallbacks(family, "");
        if mapped.is_empty() {
            return false;
        }
        let wide: Vec<u16> = mapped.encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: `self.0` holds an `IDWriteFontSet`; `GetMatchingFonts` is slot 11 and
        // `GetFontCount` is slot 3. `wide` is null-terminated UTF-16 valid for the call.
        unsafe {
            let get_matching: GetMatchingFonts = std::mem::transmute(self.0.slot(11));
            let mut raw_filtered = std::ptr::null_mut();
            if get_matching(
                self.0.0,
                wide.as_ptr(),
                DWRITE_FONT_WEIGHT_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                DWRITE_FONT_STYLE_NORMAL,
                &mut raw_filtered,
            ) < 0
            {
                return false;
            }
            let Some(filtered) = ComPtr::from_raw(raw_filtered) else {
                return false;
            };
            let get_count: GetFontCount = std::mem::transmute(filtered.slot(3));
            get_count(filtered.0) > 0
        }
    }
}
