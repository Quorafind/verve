//! 窗口只记录目标尺寸，第一次呈现或读回才扩展交换链。隐藏后保留最小目标和
//! DirectComposition 绑定，下一次绘制即使没有新的 WM_SIZE 也会恢复。
//! 离屏渲染器没有窗口生命周期，直接使用原来的后端。

use std::{
    cell::RefCell,
    collections::HashMap,
    rc::{Rc, Weak},
    sync::{Arc, atomic::AtomicBool},
};

use anyhow::Result;
use gpui::{DevicePixels, GpuSpecs, PlatformAtlas, Scene, Size, WindowBackgroundAppearance};
use windows::Win32::Foundation::HWND;

use crate::{
    FontRenderingParams, directx_devices::DirectXDevices,
    directx_renderer::D3D11Renderer as Renderer,
};

const MINIMUM: Size<DevicePixels> = Size {
    width: DevicePixels(1),
    height: DevicePixels(1),
};

#[derive(Debug)]
struct Target {
    requested: Size<DevicePixels>,
    resident: bool,
}

impl Target {
    fn resize(&mut self, size: Size<DevicePixels>) -> bool {
        self.requested = size;
        self.resident
    }

    fn prepare(&mut self, resize: impl FnOnce(Size<DevicePixels>) -> Result<()>) -> Result<()> {
        if !self.resident {
            resize(self.requested)?;
            self.resident = true;
        }
        Ok(())
    }

    fn release(&mut self, resize: impl FnOnce(Size<DevicePixels>) -> Result<()>) -> Result<()> {
        if std::mem::take(&mut self.resident) {
            resize(MINIMUM)?;
        }
        Ok(())
    }
}

struct Buffers {
    target: Target,
    renderer: Renderer,
    hidden: bool,
}

impl Buffers {
    fn prepare(&mut self) -> Result<&mut Renderer> {
        self.target
            .prepare(|size| self.renderer.resize_window(size))?;
        Ok(&mut self.renderer)
    }

    fn set_visible(&mut self, visible: bool) {
        self.hidden = !visible;
        if !visible {
            self.release();
        }
    }

    fn release(&mut self) {
        self.renderer.release_draw_buffers();
        let _ = self.target.release(|size| {
            self.renderer.resize_window(size)?;
            // 隐藏后可能长期没有 Present，立即提交解除绑定和旧资源的释放。
            self.renderer.flush();
            Ok(())
        });
    }
}

thread_local! {
    // 一个窗口可能承载多个网页。注册表既不跨线程操作立即上下文，也不延长窗口寿命。
    static WINDOWS: RefCell<HashMap<isize, Weak<RefCell<Buffers>>>> = RefCell::default();
}

/// 原生窗口只订阅一次。订阅跟随窗口，不随标签关闭或分屏切换而失效。
pub fn observe_window_buffers(hwnd: isize, window: &gpui::Window) {
    let Some(entry) = WINDOWS.with(|windows| windows.borrow_mut().remove(&hwnd)) else {
        return;
    };
    let Some(buffers) = entry.upgrade() else {
        return;
    };
    buffers.borrow_mut().set_visible(window.is_visible());
    window
        .observe_window_visibility(move |visibility, window, _| {
            if let Some(buffers) = entry.upgrade() {
                buffers.borrow_mut().set_visible(visibility.is_visible());
                if visibility.is_visible() {
                    window.refresh();
                }
            }
        })
        .detach();
}

/// D3D11 presenter for one native window.
pub struct D3D11Renderer {
    hwnd: isize,
    buffers: Rc<RefCell<Buffers>>,
}

impl Drop for D3D11Renderer {
    fn drop(&mut self) {
        let _ = WINDOWS.try_with(|windows| {
            let mut windows = windows.borrow_mut();
            if windows
                .get(&self.hwnd)
                .is_some_and(|entry| entry.as_ptr() == Rc::as_ptr(&self.buffers))
            {
                windows.remove(&self.hwnd);
            }
        });
    }
}

impl D3D11Renderer {
    pub(crate) fn new(
        hwnd: HWND,
        devices: &DirectXDevices,
        disable_composition: bool,
        params: FontRenderingParams,
        invalidate: Arc<AtomicBool>,
    ) -> Result<Self> {
        let renderer = Renderer::new(hwnd, devices, disable_composition, params, invalidate)?;
        let buffers = Rc::new(RefCell::new(Buffers {
            target: Target {
                requested: MINIMUM,
                resident: false,
            },
            renderer,
            hidden: false,
        }));
        let hwnd = hwnd.0 as isize;
        WINDOWS.with(|windows| windows.borrow_mut().insert(hwnd, Rc::downgrade(&buffers)));
        Ok(Self { hwnd, buffers })
    }

    /// Retain normal live resizing once a window has presented a frame.
    pub fn resize(&mut self, size: Size<DevicePixels>) {
        let mut buffers = self.buffers.borrow_mut();
        if buffers.target.resize(size) && buffers.renderer.resize_window(size).is_err() {
            buffers.target.resident = false;
        }
    }

    /// Reacquire the latest requested size before presenting a scene.
    pub fn draw(&mut self, scene: &Scene, background: WindowBackgroundAppearance) -> Result<()> {
        let mut buffers = self.buffers.borrow_mut();
        // WM_SHOWWINDOW 可能先请求呈现，再投递可见性通知。等待 GPUI 重建场景，
        // 不把释放纹理时的空场景送到屏幕。
        if buffers.hidden {
            return Ok(());
        }
        buffers.prepare()?.draw(scene, background)
    }

    /// Explicit readback also requires the full target, even before first presentation.
    #[cfg(feature = "test-support")]
    pub fn render_to_image(
        &mut self,
        scene: &Scene,
        background: WindowBackgroundAppearance,
    ) -> Result<gpui::BgraImage> {
        let mut buffers = self.buffers.borrow_mut();
        let image = buffers.prepare()?.render_to_image(scene, background);
        if buffers.hidden {
            buffers.release();
        }
        image
    }

    pub(crate) fn handle_device_lost(&mut self, devices: &DirectXDevices) -> Result<()> {
        self.buffers
            .borrow_mut()
            .renderer
            .handle_device_lost(devices)
    }

    /// Resume drawing after GPUI has rebuilt its scene.
    pub fn mark_drawable(&mut self) {
        self.buffers.borrow_mut().renderer.mark_drawable();
    }

    /// Access this window's atlas. Scene entries are retired by GPUI itself.
    pub fn sprite_atlas(&self) -> Rc<dyn PlatformAtlas> {
        self.buffers.borrow().renderer.sprite_atlas()
    }

    /// Return the active adapter's details.
    pub fn gpu_specs(&self) -> Result<GpuSpecs> {
        self.buffers.borrow().renderer.gpu_specs()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::size;

    #[cfg(feature = "test-support")]
    struct TestWindow(HWND);

    #[cfg(feature = "test-support")]
    impl Drop for TestWindow {
        fn drop(&mut self) {
            // SAFETY: 只在创建该窗口的测试线程销毁它。
            unsafe {
                let _ = windows::Win32::UI::WindowsAndMessaging::DestroyWindow(self.0);
            }
        }
    }

    #[cfg(feature = "test-support")]
    fn test_window() -> Result<TestWindow> {
        use windows::Win32::UI::WindowsAndMessaging::{CreateWindowExW, WS_POPUP};
        use windows::core::w;
        // SAFETY: 系统自带窗口类，字符串常量有效，不传递用户数据。
        Ok(TestWindow(unsafe {
            CreateWindowExW(
                Default::default(),
                w!("STATIC"),
                w!("Verve buffer test"),
                WS_POPUP,
                0,
                0,
                320,
                200,
                None,
                None,
                None,
                None,
            )?
        }))
    }

    #[cfg(feature = "test-support")]
    fn font_params() -> FontRenderingParams {
        FontRenderingParams {
            gamma_ratios: gpui::get_gamma_correction_ratios(1.8),
            grayscale_enhanced_contrast: 1.0,
            subpixel_enhanced_contrast: 0.5,
            is_bgr: false,
        }
    }

    #[cfg(feature = "test-support")]
    #[test]
    fn two_windows_share_uploads_without_reusing_scene_or_device_state() -> Result<()> {
        let a = test_window()?;
        let b = test_window()?;
        let session = crate::D3D11Session::new(false)?;
        let mut first = session.create_renderer(a.0, font_params())?;
        let mut second = session.create_renderer(b.0, font_params())?;
        let uploads = |r: &D3D11Renderer| r.buffers.borrow().renderer.uploads();
        let check = |renderer: &mut D3D11Renderer,
                     width: i32,
                     color: gpui::Hsla,
                     expected: [u8; 4]|
         -> Result<()> {
            let mut scene = Scene::default();
            scene.insert_primitive(crate::headless::tests::solid_quad(
                0.,
                0.,
                width as f32,
                20.,
                color,
            ));
            scene.finish();
            let viewport = size(DevicePixels(width), DevicePixels(20));
            renderer.resize(viewport);
            let image = renderer.render_to_image(&scene, WindowBackgroundAppearance::Opaque)?;
            assert_eq!(image.size(), viewport);
            assert_eq!(
                image.pixels()[width as usize * 10 + width as usize / 2],
                expected
            );
            Ok(())
        };
        assert!(uploads(&first).is_none() && uploads(&second).is_none());
        check(&mut first, 50, gpui::red(), [0, 0, 255, 255])?;
        assert!(uploads(&first).is_some() && uploads(&second).is_none());
        check(&mut second, 80, gpui::blue(), [255, 0, 0, 255])?;
        assert_eq!(uploads(&first), uploads(&second));
        check(&mut first, 50, gpui::red(), [0, 0, 255, 255])?;
        first.buffers.borrow_mut().set_visible(false);
        assert!(uploads(&first).is_none() && uploads(&second).is_some());
        first.buffers.borrow_mut().set_visible(true);
        let replacement = crate::D3D11Session::new(false)?;
        replacement.recover_renderer(&mut first)?;
        first.mark_drawable();
        check(&mut first, 50, gpui::red(), [0, 0, 255, 255])?;
        assert_ne!(uploads(&first), uploads(&second));
        check(&mut second, 80, gpui::blue(), [255, 0, 0, 255])?;
        Ok(())
    }

    #[cfg(feature = "test-support")]
    #[test]
    fn hidden_hwnd_releases_actual_targets_and_restores_full_readback() -> Result<()> {
        use windows::Win32::Graphics::Direct3D11::D3D11_TEXTURE2D_DESC;
        let window = test_window()?;
        let session = crate::D3D11Session::new(false)?;
        let mut renderer = session.create_renderer(window.0, font_params())?;
        let actual = |renderer: &D3D11Renderer| {
            let texture = renderer.buffers.borrow().renderer.render_target().unwrap();
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            // SAFETY: texture 在调用期间有效，desc 可写。
            unsafe { texture.GetDesc(&mut desc) };
            size(
                DevicePixels(desc.Width as i32),
                DevicePixels(desc.Height as i32),
            )
        };
        let viewport = size(DevicePixels(320), DevicePixels(200));
        renderer.resize(viewport);
        assert_eq!(actual(&renderer), MINIMUM);
        let key = window.0.0 as isize;
        for _ in 0..2 {
            renderer.buffers.borrow_mut().set_visible(true);
            let image =
                renderer.render_to_image(&Scene::default(), WindowBackgroundAppearance::Opaque)?;
            assert_eq!(image.size(), viewport);
            assert!(image.pixels().iter().all(|p| *p == [255; 4]));
            assert_eq!(actual(&renderer), viewport);
            renderer.buffers.borrow_mut().set_visible(false);
            renderer.draw(&Scene::default(), WindowBackgroundAppearance::Opaque)?;
            assert_eq!(actual(&renderer), MINIMUM);
            let hidden =
                renderer.render_to_image(&Scene::default(), WindowBackgroundAppearance::Opaque)?;
            assert_eq!(hidden.size(), viewport);
            assert_eq!(hidden.as_bytes(), image.as_bytes());
            assert_eq!(actual(&renderer), MINIMUM);
            assert!(renderer.buffers.borrow().renderer.uploads().is_none());
        }
        drop(renderer);
        assert!(WINDOWS.with(|windows| !windows.borrow().contains_key(&key)));
        Ok(())
    }

    #[test]
    fn hidden_resize_is_coalesced_and_a_restore_needs_no_resize_event() -> Result<()> {
        let mut target = Target {
            requested: MINIMUM,
            resident: false,
        };
        let large = size(DevicePixels(884), DevicePixels(541));
        let small = size(DevicePixels(434), DevicePixels(241));
        let mut calls = Vec::new();
        let mut record = |s| {
            calls.push(s);
            Ok(())
        };
        assert!(!target.resize(small));
        assert!(!target.resize(large));
        target.release(&mut record)?;
        target.prepare(&mut record)?;
        target.prepare(&mut record)?;
        target.release(&mut record)?;
        target.release(&mut record)?;
        target.prepare(&mut record)?;
        assert!(target.resize(large));
        target.release(&mut record)?;
        assert!(!target.resize(small));
        target.prepare(&mut record)?;
        assert_eq!(calls, [large, MINIMUM, large, MINIMUM, small]);
        Ok(())
    }

    #[test]
    fn failed_resize_keeps_the_requested_size_for_device_recovery() -> Result<()> {
        let requested = size(DevicePixels(1280), DevicePixels(720));
        let mut target = Target {
            requested,
            resident: true,
        };
        assert!(target.release(|_| anyhow::bail!("device lost")).is_err());
        assert!(target.prepare(|_| anyhow::bail!("not ready")).is_err());
        target.prepare(|s| {
            assert_eq!(s, requested);
            Ok(())
        })?;
        assert!(target.resident);
        Ok(())
    }
}
