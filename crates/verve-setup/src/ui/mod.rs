//! Win32 frameless rounded window host with 60 FPS animation timer, Per-Monitor DPI v2,
//! live system dark/light theme sync, GDI ClearType text compositing, and PNG snapshot helper.

pub mod canvas;
pub mod layout;

#[cfg(not(windows))]
pub fn run_gui(
    _model: layout::Model,
    _dark_override: Option<bool>,
    _lang: crate::cli::Lang,
) -> Result<(), String> {
    Err("Verve Setup GUI currently targets Windows; use --silent on other platforms".to_owned())
}

#[cfg(not(windows))]
pub fn render_snapshot_png(
    _model: &layout::Model,
    _dark: bool,
    _lang: crate::cli::Lang,
    _out_path: &std::path::Path,
) -> Result<(), String> {
    Err("PNG snapshot rendering with GDI ClearType is only available on Windows".to_owned())
}

#[cfg(windows)]
mod win_gui {
    use std::ffi::c_void;
    use std::path::Path;
    use std::ptr::{null, null_mut};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Instant;

    use tiny_skia::Pixmap;
    use windows_sys::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
    use windows_sys::Win32::Graphics::Dwm::{
        DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
        DwmSetWindowAttribute,
    };
    use windows_sys::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BeginPaint, BitBlt, CLEARTYPE_QUALITY,
        CLIP_DEFAULT_PRECIS, CreateCompatibleDC, CreateDIBSection, CreateFontW, DEFAULT_CHARSET,
        DEFAULT_PITCH, DIB_RGB_COLORS, DT_CENTER, DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_RIGHT,
        DT_SINGLELINE, DT_VCENTER, DT_WORDBREAK, DeleteDC, DeleteObject, DrawTextW, EndPaint,
        FF_DONTCARE, GdiFlush, HDC, InvalidateRect, OUT_DEFAULT_PRECIS, PAINTSTRUCT, SRCCOPY,
        SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
    };
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::Controls::WM_MOUSELEAVE;
    use windows_sys::Win32::UI::HiDpi::{
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForWindow, SetProcessDpiAwarenessContext,
    };
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent, VK_ESCAPE, VK_RETURN,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CS_HREDRAW, CS_VREDRAW, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
        GWLP_USERDATA, GetClientRect, GetMessageW, GetSystemMetrics, GetWindowLongPtrW,
        GetWindowRect, HTCAPTION, HTCLIENT, IDC_ARROW, IDC_HAND, KillTimer, LoadCursorW, LoadIconW,
        MSG, PostMessageW, PostQuitMessage, RegisterClassExW, SM_CXSCREEN, SM_CYSCREEN,
        SW_MINIMIZE, SW_SHOW, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOZORDER, SetCursor, SetTimer,
        SetWindowLongPtrW, SetWindowPos, ShowWindow, TranslateMessage, WM_APP, WM_CLOSE,
        WM_DESTROY, WM_DPICHANGED, WM_ERASEBKGND, WM_KEYDOWN, WM_LBUTTONDOWN, WM_LBUTTONUP,
        WM_MOUSEMOVE, WM_NCHITTEST, WM_PAINT, WM_SETCURSOR, WM_SETTINGCHANGE, WM_TIMER,
        WNDCLASSEXW, WS_EX_APPWINDOW, WS_MINIMIZEBOX, WS_POPUP, WS_SYSMENU,
    };

    use crate::anim::BrandAnimator;
    use crate::cli::{Edition, Lang};
    use crate::install::{self, InstallConfig, InstallResult, Progress};
    use crate::theme::{Palette, Strings};
    use crate::ui::canvas::{self, FontKind, TextAlign, TextDraw};
    use crate::ui::layout::{ControlId, Model, Screen, TITLEBAR_HEIGHT, WINDOW_WIDTH};
    use crate::windows_sys_ext as sys;

    const TIMER_ANIM: usize = 1;
    const WM_APP_WORKER: u32 = WM_APP + 10;

    enum WorkerEvent {
        Progress(Progress),
        Installed(Result<InstallResult, String>),
        Uninstalled(Result<bool, String>),
    }

    struct WindowApp {
        hwnd: HWND,
        model: Model,
        animator: BrandAnimator,
        dark_override: Option<bool>,
        dark: bool,
        lang: Lang,
        scale: f32,
        last_tick: Instant,
        timer_active: bool,
        tracking_mouse: bool,
        cancel: Option<Arc<AtomicBool>>,
        inbox: Arc<Mutex<Vec<WorkerEvent>>>,
    }

    impl WindowApp {
        fn palette(&self) -> Palette {
            Palette::for_dark(self.dark)
        }

        fn strings(&self) -> Strings {
            Strings::for_lang(self.lang)
        }

        fn sync_timer(&mut self) {
            let want = self.model.needs_animation_timer();
            if want && !self.timer_active {
                self.last_tick = Instant::now();
                // SAFETY: Valid window handle and timer identifier.
                unsafe {
                    SetTimer(self.hwnd, TIMER_ANIM, 16, None);
                }
                self.timer_active = true;
            } else if !want && self.timer_active {
                // SAFETY: Matches active timer id on valid window.
                unsafe {
                    KillTimer(self.hwnd, TIMER_ANIM);
                }
                self.timer_active = false;
            }
        }

        fn invalidate(&self) {
            // SAFETY: Valid HWND; triggers standard WM_PAINT repaint.
            unsafe {
                InvalidateRect(self.hwnd, null(), 0);
            }
        }

        fn resize_for_model(&self) {
            let w = (WINDOW_WIDTH * self.scale).round() as i32;
            let h = (self.model.logical_height() * self.scale).round() as i32;
            // SAFETY: Valid HWND; preserves position and z-order.
            unsafe {
                SetWindowPos(
                    self.hwnd,
                    null_mut(),
                    0,
                    0,
                    w,
                    h,
                    SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
            self.invalidate();
        }

        fn start_install(&mut self) {
            let cancel = Arc::new(AtomicBool::new(false));
            self.cancel = Some(Arc::clone(&cancel));
            self.model.work_elapsed = 0.0;
            self.model.screen = Screen::Installing {
                stage: install::Stage::Resolving,
                fraction: 0.04,
                detail: String::new(),
            };
            self.resize_for_model();
            self.sync_timer();

            let self_exe = std::env::current_exe().unwrap_or_default();
            let cfg = InstallConfig {
                install_dir: self.model.install_dir.clone(),
                edition: self.model.edition,
                version: self.model.version_override.clone(),
                desktop_shortcut: self.model.desktop_shortcut,
                register_default_browser: self.model.register_default_browser,
                skip_system_integration: self.model.skip_system_integration,
                offline_zip: self.model.offline_zip.clone(),
                embedded: self.model.embedded.clone(),
                self_exe,
                api_base: self.model.api_base.clone(),
            };
            let inbox = Arc::clone(&self.inbox);
            let hwnd_val = self.hwnd as usize;
            std::thread::spawn(move || {
                let notify = |ev: WorkerEvent| {
                    if let Ok(mut q) = inbox.lock() {
                        q.push(ev);
                    }
                    // SAFETY: PostMessageW is thread-safe; HWND stays valid while window exists.
                    unsafe {
                        PostMessageW(hwnd_val as HWND, WM_APP_WORKER, 0, 0);
                    }
                };
                let res = install::run_install(&cfg, &cancel, |p| notify(WorkerEvent::Progress(p)));
                notify(WorkerEvent::Installed(res));
            });
        }

        fn start_uninstall(&mut self) {
            self.model.work_elapsed = 0.0;
            self.model.screen = Screen::Uninstalling {
                fraction: 0.12,
                detail: String::new(),
            };
            self.sync_timer();
            self.invalidate();

            let dir = self.model.install_dir.clone();
            let remove_data = self.model.remove_user_data;
            let skip_sys = self.model.skip_system_integration;
            let inbox = Arc::clone(&self.inbox);
            let hwnd_val = self.hwnd as usize;
            std::thread::spawn(move || {
                let notify = |ev: WorkerEvent| {
                    if let Ok(mut q) = inbox.lock() {
                        q.push(ev);
                    }
                    // SAFETY: Thread-safe wake to UI window message loop.
                    unsafe {
                        PostMessageW(hwnd_val as HWND, WM_APP_WORKER, 0, 0);
                    }
                };
                let res = install::run_uninstall(&dir, remove_data, skip_sys, |p| {
                    notify(WorkerEvent::Progress(p))
                });
                notify(WorkerEvent::Uninstalled(res));
            });
        }

        fn drain_worker(&mut self) {
            let events: Vec<WorkerEvent> = match self.inbox.lock() {
                Ok(mut q) => q.drain(..).collect(),
                Err(_) => return,
            };
            let mut dirty = false;
            for ev in events {
                dirty = true;
                match ev {
                    WorkerEvent::Progress(p) => match &mut self.model.screen {
                        Screen::Installing {
                            stage,
                            fraction,
                            detail,
                        } => {
                            *stage = p.stage;
                            if let Some(f) = p.fraction {
                                *fraction = f;
                            }
                            *detail = p.detail;
                        }
                        Screen::Uninstalling { fraction, detail } => {
                            if let Some(f) = p.fraction {
                                *fraction = f;
                            }
                            *detail = p.detail;
                        }
                        _ => {}
                    },
                    WorkerEvent::Installed(res) => {
                        self.cancel = None;
                        match res {
                            Ok(done) => {
                                if self.model.launch_after && !self.model.skip_system_integration {
                                    let _ = sys::launch_browser(&done.exe_path);
                                }
                                self.model.screen = Screen::Done {
                                    version: done.version,
                                    edition: done.edition,
                                    exe_path: done.exe_path,
                                    registered_default_browser: done.registered_default_browser,
                                };
                            }
                            Err(msg) if msg == "cancelled" => {
                                self.model.screen = Screen::Ready;
                            }
                            Err(msg) => {
                                self.model.screen = Screen::Failed { message: msg };
                            }
                        }
                        self.resize_for_model();
                        self.sync_timer();
                    }
                    WorkerEvent::Uninstalled(res) => {
                        match res {
                            Ok(needs_self_delete) => {
                                self.model.screen = Screen::UninstallDone { needs_self_delete };
                            }
                            Err(msg) => {
                                self.model.screen = Screen::Failed { message: msg };
                            }
                        }
                        self.sync_timer();
                    }
                }
            }
            if dirty {
                self.invalidate();
            }
        }

        fn activate_primary(&mut self) {
            match &self.model.screen {
                Screen::Ready => self.start_install(),
                Screen::Done { exe_path, .. } => {
                    let _ = sys::launch_browser(exe_path);
                    self.request_close();
                }
                Screen::UninstallConfirm => self.start_uninstall(),
                Screen::UninstallDone { needs_self_delete } => {
                    if *needs_self_delete {
                        sys::schedule_self_delete(&self.model.install_dir);
                    }
                    self.request_close();
                }
                _ => {}
            }
        }

        fn activate(&mut self, control: ControlId) {
            match control {
                ControlId::Minimize => {
                    // SAFETY: Minimizes our own window.
                    unsafe {
                        ShowWindow(self.hwnd, SW_MINIMIZE);
                    }
                }
                ControlId::Close => {
                    if let Some(cancel) = &self.cancel {
                        cancel.store(true, Ordering::Relaxed);
                    }
                    self.request_close();
                }
                ControlId::PrimaryAction => self.activate_primary(),
                ControlId::ToggleOptions => {
                    self.model.options_expanded = !self.model.options_expanded;
                    self.resize_for_model();
                }
                ControlId::EditionGpui => {
                    self.model.edition = Edition::Gpui;
                    self.invalidate();
                }
                ControlId::EditionRune => {
                    self.model.edition = Edition::Rune;
                    self.invalidate();
                }
                ControlId::BrowseDir => {
                    if let Some(dir) = sys::browse_for_folder(self.hwnd) {
                        self.model.install_dir = dir;
                        self.invalidate();
                    }
                }
                ControlId::CheckDesktop => {
                    self.model.desktop_shortcut = !self.model.desktop_shortcut;
                    self.invalidate();
                }
                ControlId::CheckDefaultBrowser => {
                    self.model.register_default_browser = !self.model.register_default_browser;
                    self.invalidate();
                }
                ControlId::CheckLaunchAfter => {
                    self.model.launch_after = !self.model.launch_after;
                    self.invalidate();
                }
                ControlId::CheckRemoveData => {
                    self.model.remove_user_data = !self.model.remove_user_data;
                    self.invalidate();
                }
                ControlId::CancelInstall => {
                    if let Some(cancel) = &self.cancel {
                        cancel.store(true, Ordering::Relaxed);
                    }
                }
                ControlId::SetDefaultBrowser => {
                    let _ = sys::open_default_browser_settings();
                }
                ControlId::OpenFolder => {
                    sys::open_folder(&self.model.install_dir);
                }
                ControlId::RetryInstall => {
                    self.start_install();
                }
                ControlId::ChooseOfflineZip => {
                    if let Some(zip) = sys::browse_for_zip(self.hwnd) {
                        self.model.offline_zip = Some(zip);
                        self.start_install();
                    }
                }
            }
        }

        fn on_timer(&mut self) {
            let now = Instant::now();
            let dt = now.duration_since(self.last_tick).as_secs_f32().min(0.1);
            self.last_tick = now;
            if self.model.intro_elapsed < crate::anim::INTRO_DURATION_SECS {
                self.model.intro_elapsed += dt;
            }
            if matches!(
                self.model.screen,
                Screen::Installing { .. } | Screen::Uninstalling { .. }
            ) {
                self.model.work_elapsed += dt;
            }
            self.sync_timer();
            self.invalidate();
        }

        fn on_nchittest(&self, lparam: LPARAM) -> LRESULT {
            let mut pt = POINT {
                x: lo_i16(lparam) as i32,
                y: hi_i16(lparam) as i32,
            };
            let mut rc = RECT::default();
            // SAFETY: Valid HWND.
            unsafe {
                GetWindowRect(self.hwnd, &mut rc);
            }
            pt.x -= rc.left;
            pt.y -= rc.top;
            let lx = pt.x as f32 / self.scale;
            let ly = pt.y as f32 / self.scale;
            if ly < TITLEBAR_HEIGHT && self.model.hit_test(lx, ly).is_none() {
                HTCAPTION as LRESULT
            } else {
                HTCLIENT as LRESULT
            }
        }

        fn on_mouse_move(&mut self, lparam: LPARAM) {
            if !self.tracking_mouse {
                let mut tme = TRACKMOUSEEVENT {
                    cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: self.hwnd,
                    dwHoverTime: 0,
                };
                // SAFETY: Valid TRACKMOUSEEVENT struct for this HWND.
                unsafe {
                    TrackMouseEvent(&mut tme);
                }
                self.tracking_mouse = true;
            }
            let lx = lo_i16(lparam) / self.scale;
            let ly = hi_i16(lparam) / self.scale;
            let next = self.model.hit_test(lx, ly);
            if self.model.hovered != next {
                self.model.hovered = next;
                self.invalidate();
            }
        }

        fn on_mouse_leave(&mut self) {
            self.tracking_mouse = false;
            if self.model.hovered.is_some() || self.model.pressed.is_some() {
                self.model.hovered = None;
                self.model.pressed = None;
                self.invalidate();
            }
        }

        fn on_set_cursor(&self) {
            let cursor_id = if self.model.hovered.is_some() {
                IDC_HAND
            } else {
                IDC_ARROW
            };
            // SAFETY: Loads and sets a standard system cursor.
            unsafe {
                SetCursor(LoadCursorW(null_mut(), cursor_id));
            }
        }

        fn on_dpi_changed(&mut self, wparam: WPARAM) {
            let new_dpi = (wparam & 0xFFFF) as f32;
            if new_dpi > 0.0 {
                self.scale = (new_dpi / 96.0).clamp(1.0, 4.0);
                self.resize_for_model();
            }
        }

        fn on_mouse_down(&mut self, lparam: LPARAM) {
            let lx = lo_i16(lparam) / self.scale;
            let ly = hi_i16(lparam) / self.scale;
            self.model.pressed = self.model.hit_test(lx, ly);
            if self.model.pressed.is_some() {
                self.invalidate();
            }
        }

        fn on_mouse_up(&mut self, lparam: LPARAM) {
            let lx = lo_i16(lparam) / self.scale;
            let ly = hi_i16(lparam) / self.scale;
            let hit = self.model.hit_test(lx, ly);
            let pressed = self.model.pressed.take();
            self.invalidate();
            if let Some(cid) = pressed
                && Some(cid) == hit
            {
                self.activate(cid);
            }
        }

        fn on_setting_change(&mut self) {
            if self.dark_override.is_none() {
                let next = sys::detect_dark_mode();
                if self.dark != next {
                    self.dark = next;
                    apply_dwm_style(self.hwnd, self.dark);
                    self.invalidate();
                }
            }
        }

        fn on_close(&self) {
            if let Some(cancel) = &self.cancel {
                cancel.store(true, Ordering::Relaxed);
            }
            if let Screen::UninstallDone {
                needs_self_delete: true,
            } = &self.model.screen
            {
                sys::schedule_self_delete(&self.model.install_dir);
            }
            // SAFETY: Standard window destruction.
            unsafe {
                DestroyWindow(self.hwnd);
            }
        }

        fn on_key_down(&mut self, vk: u16) {
            if vk == VK_RETURN {
                match &self.model.screen {
                    Screen::Ready | Screen::Done { .. } | Screen::UninstallDone { .. } => {
                        self.activate(ControlId::PrimaryAction);
                    }
                    _ => {}
                }
            } else if vk == VK_ESCAPE
                && !matches!(
                    self.model.screen,
                    Screen::Installing { .. } | Screen::Uninstalling { .. }
                )
            {
                self.activate(ControlId::Close);
            }
        }

        fn request_close(&self) {
            // SAFETY: Valid window handle.
            unsafe {
                DestroyWindow(self.hwnd);
            }
        }

        fn paint(&mut self) {
            let mut ps = PAINTSTRUCT::default();
            // SAFETY: Standard BeginPaint/EndPaint pair inside WM_PAINT.
            let hdc = unsafe { BeginPaint(self.hwnd, &mut ps) };
            if hdc.is_null() {
                return;
            }
            let mut rc = RECT::default();
            // SAFETY: Queries client rect of valid HWND.
            unsafe {
                GetClientRect(self.hwnd, &mut rc);
            }
            let w = (rc.right - rc.left).max(1) as u32;
            let h = (rc.bottom - rc.top).max(1) as u32;

            let palette = self.palette();
            let strings = self.strings();
            if let Some(frame) = canvas::render_frame(
                &self.model,
                &mut self.animator,
                palette,
                strings,
                self.scale,
            ) {
                composite_and_blit(
                    hdc,
                    w,
                    h,
                    &frame.pixmap,
                    &frame.texts,
                    self.scale,
                    self.lang,
                );
            }
            // SAFETY: Matches BeginPaint.
            unsafe {
                EndPaint(self.hwnd, &ps);
            }
        }
    }

    fn rgb_to_colorref(rgb: u32) -> COLORREF {
        let r = (rgb >> 16) & 0xFF;
        let g = (rgb >> 8) & 0xFF;
        let b = rgb & 0xFF;
        r | (g << 8) | (b << 16)
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn draw_gdi_texts(hdc: HDC, texts: &[TextDraw], scale: f32, lang: Lang) {
        // SAFETY: Valid memory HDC bound to our DIB section.
        unsafe {
            SetBkMode(hdc, TRANSPARENT as i32);
        }
        let ui_face = match lang {
            Lang::Zh => wide("Microsoft YaHei UI"),
            Lang::En => wide("Segoe UI"),
        };
        let mono_face = wide("Consolas");

        for item in texts {
            if item.text.is_empty() {
                continue;
            }
            let height_px = -((item.size_pt * scale).round().max(8.0) as i32);
            let face = match item.font {
                FontKind::Ui => ui_face.as_ptr(),
                FontKind::Mono => mono_face.as_ptr(),
            };
            // SAFETY: Creates a temporary GDI font handle, draws text, then restores and deletes it.
            unsafe {
                let font = CreateFontW(
                    height_px,
                    0,
                    0,
                    0,
                    item.weight,
                    0,
                    0,
                    0,
                    DEFAULT_CHARSET as u32,
                    OUT_DEFAULT_PRECIS as u32,
                    CLIP_DEFAULT_PRECIS as u32,
                    CLEARTYPE_QUALITY as u32,
                    (DEFAULT_PITCH | FF_DONTCARE) as u32,
                    face,
                );
                let prev = SelectObject(hdc, font);
                SetTextColor(hdc, rgb_to_colorref(item.color));
                let mut rc = RECT {
                    left: (item.rect.x * scale).round() as i32,
                    top: (item.rect.y * scale).round() as i32,
                    right: ((item.rect.x + item.rect.w) * scale).round() as i32,
                    bottom: ((item.rect.y + item.rect.h) * scale).round() as i32,
                };
                let mut flags = DT_NOPREFIX;
                flags |= match item.align {
                    TextAlign::Left => DT_LEFT,
                    TextAlign::Center => DT_CENTER,
                    TextAlign::Right => DT_RIGHT,
                };
                if item.multiline {
                    flags |= DT_WORDBREAK;
                } else {
                    flags |= DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS;
                }
                let text_w: Vec<u16> = item.text.encode_utf16().collect();
                DrawTextW(hdc, text_w.as_ptr(), text_w.len() as i32, &mut rc, flags);
                SelectObject(hdc, prev);
                DeleteObject(font);
            }
        }
    }

    fn render_into_dib(
        ref_hdc: HDC,
        width: u32,
        height: u32,
        pixmap: &Pixmap,
        texts: &[TextDraw],
        scale: f32,
        lang: Lang,
    ) -> Option<(HDC, *mut c_void, *mut u8, usize)> {
        // SAFETY: Allocates a compatible DC and 32-bit top-down BGRA DIB section.
        unsafe {
            let mem_dc = CreateCompatibleDC(ref_hdc);
            if mem_dc.is_null() {
                return None;
            }
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: width as i32,
                    biHeight: -(height as i32),
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB,
                    biSizeImage: 0,
                    biXPelsPerMeter: 0,
                    biYPelsPerMeter: 0,
                    biClrUsed: 0,
                    biClrImportant: 0,
                },
                bmiColors: [Default::default()],
            };
            let mut bits: *mut c_void = null_mut();
            let dib = CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
            if dib.is_null() || bits.is_null() {
                DeleteDC(mem_dc);
                return None;
            }
            let old = SelectObject(mem_dc, dib);

            let copy_w = width.min(pixmap.width()) as usize;
            let copy_h = height.min(pixmap.height()) as usize;
            let dst_stride = width as usize * 4;
            let src_stride = pixmap.width() as usize * 4;
            let src_data = pixmap.data();
            let dst_slice = std::slice::from_raw_parts_mut(
                bits.cast::<u8>(),
                width as usize * height as usize * 4,
            );

            for y in 0..copy_h {
                let srow = &src_data[y * src_stride..y * src_stride + copy_w * 4];
                let drow = &mut dst_slice[y * dst_stride..y * dst_stride + copy_w * 4];
                for (sp, dp) in srow
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .zip(drow.as_chunks_mut::<4>().0.iter_mut())
                {
                    // tiny-skia stores premultiplied RGBA; Win32 DIB expects BGRA.
                    dp[0] = sp[2];
                    dp[1] = sp[1];
                    dp[2] = sp[0];
                    dp[3] = 255;
                }
            }

            draw_gdi_texts(mem_dc, texts, scale, lang);
            GdiFlush();
            let _ = old;
            Some((
                mem_dc,
                dib,
                bits.cast::<u8>(),
                width as usize * height as usize * 4,
            ))
        }
    }

    fn composite_and_blit(
        target_hdc: HDC,
        width: u32,
        height: u32,
        pixmap: &Pixmap,
        texts: &[TextDraw],
        scale: f32,
        lang: Lang,
    ) {
        let Some((mem_dc, dib, _, _)) =
            render_into_dib(target_hdc, width, height, pixmap, texts, scale, lang)
        else {
            return;
        };
        // SAFETY: Valid compatible memory DC and DIB section; released immediately after BitBlt.
        unsafe {
            BitBlt(
                target_hdc,
                0,
                0,
                width as i32,
                height as i32,
                mem_dc,
                0,
                0,
                SRCCOPY,
            );
            DeleteObject(dib);
            DeleteDC(mem_dc);
        }
    }

    /// Headlessly renders one frame (including ClearType GDI text) to a PNG file for visual verification.
    pub fn render_snapshot_png(
        model: &Model,
        dark: bool,
        lang: Lang,
        out_path: &Path,
    ) -> Result<(), String> {
        let scale = 2.0_f32;
        let mut animator = BrandAnimator::new((96.0 * scale) as u32);
        let frame = canvas::render_frame(
            model,
            &mut animator,
            Palette::for_dark(dark),
            Strings::for_lang(lang),
            scale,
        )
        .ok_or_else(|| "failed to allocate snapshot pixmap".to_owned())?;
        let w = frame.pixmap.width();
        let h = frame.pixmap.height();
        let (mem_dc, dib, bits, byte_len) =
            render_into_dib(null_mut(), w, h, &frame.pixmap, &frame.texts, scale, lang)
                .ok_or_else(|| "failed to create GDI DIB for snapshot".to_owned())?;
        let mut out_pm =
            Pixmap::new(w, h).ok_or_else(|| "failed to allocate output pixmap".to_owned())?;
        // SAFETY: `bits` points to `byte_len` valid BGRA bytes while `dib` is alive.
        unsafe {
            let src = std::slice::from_raw_parts(bits, byte_len);
            let dst = out_pm.data_mut();
            for (sp, dp) in src
                .as_chunks::<4>()
                .0
                .iter()
                .zip(dst.as_chunks_mut::<4>().0.iter_mut())
            {
                dp[0] = sp[2];
                dp[1] = sp[1];
                dp[2] = sp[0];
                dp[3] = 255;
            }
            DeleteObject(dib);
            DeleteDC(mem_dc);
        }
        out_pm
            .save_png(out_path)
            .map_err(|err| format!("failed to write PNG '{}': {err}", out_path.display()))
    }

    fn apply_dwm_style(hwnd: HWND, dark: bool) {
        let round: u32 = DWMWCP_ROUND as u32;
        let dark_val: i32 = i32::from(dark);
        // SAFETY: Best-effort DWM attributes; Windows 10 gracefully ignores unsupported attributes.
        unsafe {
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_WINDOW_CORNER_PREFERENCE as u32,
                (&round as *const u32).cast::<c_void>(),
                std::mem::size_of::<u32>() as u32,
            );
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_USE_IMMERSIVE_DARK_MODE as u32,
                (&dark_val as *const i32).cast::<c_void>(),
                std::mem::size_of::<i32>() as u32,
            );
        }
    }

    fn lo_i16(lparam: LPARAM) -> f32 {
        (lparam as i16) as f32
    }

    fn hi_i16(lparam: LPARAM) -> f32 {
        ((lparam >> 16) as i16) as f32
    }

    unsafe extern "system" fn wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        // SAFETY: GWLP_USERDATA holds our boxed `WindowApp` pointer between creation and WM_DESTROY.
        let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut WindowApp };
        if ptr.is_null() {
            // SAFETY: Standard fallback before state attachment.
            return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
        }
        // SAFETY: Single-threaded UI message loop owns exclusive access to `WindowApp`.
        let app = unsafe { &mut *ptr };

        match msg {
            WM_ERASEBKGND => 1,
            WM_PAINT => {
                app.paint();
                0
            }
            WM_TIMER if wparam == TIMER_ANIM => {
                app.on_timer();
                0
            }
            WM_APP_WORKER => {
                app.drain_worker();
                0
            }
            WM_NCHITTEST => app.on_nchittest(lparam),
            WM_MOUSEMOVE => {
                app.on_mouse_move(lparam);
                0
            }
            WM_MOUSELEAVE => {
                app.on_mouse_leave();
                0
            }
            WM_SETCURSOR => {
                app.on_set_cursor();
                1
            }
            WM_LBUTTONDOWN => {
                app.on_mouse_down(lparam);
                0
            }
            WM_LBUTTONUP => {
                app.on_mouse_up(lparam);
                0
            }
            WM_KEYDOWN => {
                app.on_key_down(wparam as u16);
                0
            }
            WM_SETTINGCHANGE => {
                app.on_setting_change();
                0
            }
            WM_DPICHANGED => {
                app.on_dpi_changed(wparam);
                0
            }
            WM_CLOSE => {
                app.on_close();
                0
            }
            WM_DESTROY => {
                if app.timer_active {
                    // SAFETY: Stops active animation timer before freeing WindowApp.
                    unsafe {
                        KillTimer(hwnd, TIMER_ANIM);
                    }
                    app.timer_active = false;
                }
                // SAFETY: Detach pointer and free Box exactly once on WM_DESTROY.
                unsafe {
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                    drop(Box::from_raw(ptr));
                    PostQuitMessage(0);
                }
                0
            }
            _ => {
                // SAFETY: Standard default message handler.
                unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
            }
        }
    }

    fn create_setup_window(lang: Lang, logical_h: f32) -> Result<(HWND, f32), String> {
        // SAFETY: Opts process into Per-Monitor DPI v2 and creates the centered frameless window.
        unsafe {
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let hinst = GetModuleHandleW(null());
            let class_name = wide("VerveBrowserSetupWindow");
            // MAKEINTRESOURCEW(1) refers to the embedded ICO resource ID 1.
            let icon = LoadIconW(hinst, std::ptr::without_provenance::<u16>(1));
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: Some(wnd_proc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: hinst,
                hIcon: icon,
                hCursor: LoadCursorW(null_mut(), IDC_ARROW),
                hbrBackground: null_mut(),
                lpszMenuName: null(),
                lpszClassName: class_name.as_ptr(),
                hIconSm: icon,
            };
            if RegisterClassExW(&wc) == 0 {
                return Err("failed to register Verve Setup window class".to_owned());
            }

            let title = wide(Strings::for_lang(lang).window_title);
            let init_w = WINDOW_WIDTH.round() as i32;
            let init_h = logical_h.round() as i32;
            let screen_w = GetSystemMetrics(SM_CXSCREEN);
            let screen_h = GetSystemMetrics(SM_CYSCREEN);
            let hwnd = CreateWindowExW(
                WS_EX_APPWINDOW,
                class_name.as_ptr(),
                title.as_ptr(),
                WS_POPUP | WS_MINIMIZEBOX | WS_SYSMENU,
                ((screen_w - init_w) / 2).max(0),
                ((screen_h - init_h) / 2).max(0),
                init_w,
                init_h,
                null_mut(),
                null_mut(),
                hinst,
                null(),
            );
            if hwnd.is_null() {
                return Err("failed to create Verve Setup window".to_owned());
            }

            let dpi = GetDpiForWindow(hwnd);
            let scale = if dpi > 0 {
                (dpi as f32 / 96.0).clamp(1.0, 4.0)
            } else {
                1.0
            };
            let real_w = (WINDOW_WIDTH * scale).round() as i32;
            let real_h = (logical_h * scale).round() as i32;
            SetWindowPos(
                hwnd,
                null_mut(),
                ((screen_w - real_w) / 2).max(0),
                ((screen_h - real_h) / 2).max(0),
                real_w,
                real_h,
                SWP_NOZORDER,
            );
            Ok((hwnd, scale))
        }
    }

    pub fn run_gui(model: Model, dark_override: Option<bool>, lang: Lang) -> Result<(), String> {
        let (hwnd, scale) = create_setup_window(lang, model.logical_height())?;
        let dark = dark_override.unwrap_or_else(sys::detect_dark_mode);
        apply_dwm_style(hwnd, dark);

        let mut app = Box::new(WindowApp {
            hwnd,
            model,
            animator: BrandAnimator::new((96.0 * scale) as u32),
            dark_override,
            dark,
            lang,
            scale,
            last_tick: Instant::now(),
            timer_active: false,
            tracking_mouse: false,
            cancel: None,
            inbox: Arc::new(Mutex::new(Vec::new())),
        });
        app.sync_timer();
        // SAFETY: Stores WindowApp pointer in GWLP_USERDATA and runs the Win32 message loop.
        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, Box::into_raw(app) as isize);
            ShowWindow(hwnd, SW_SHOW);
            InvalidateRect(hwnd, null(), 0);

            let mut msg = MSG::default();
            while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        Ok(())
    }
}

#[cfg(windows)]
pub use win_gui::{render_snapshot_png, run_gui};
