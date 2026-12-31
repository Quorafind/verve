//! 网页缩放。比例按网站保存，由窗口告知每个标签何时更新。

use super::TabSession;
#[cfg(feature = "renderer-process")]
use super::{Job, Renderer};
use crate::zoom::Step;

impl TabSession {
    /// 当前页面的缩放比例，单位为百分比。
    pub fn zoom(&self) -> u16 {
        self.zoom
    }

    /// 缩放当前网站，返回新比例。同一 Profile 里打开该网站的其他标签随后各自更新。
    /// 页面不支持缩放时返回 `None`。
    pub fn step_zoom(&mut self, step: Step) -> Option<(u16, std::io::Result<()>)> {
        if !self.zoomable() {
            return None;
        }
        let stepped = self.cookies.zooms().step(self.url(), step);
        self.sync_zoom();
        stepped
    }

    /// 缩放发生在子进程的绘制中。与窗口同进程的页面没有这一层。
    fn zoomable(&self) -> bool {
        match &self.renderer {
            #[cfg(feature = "renderer-process")]
            Some(Renderer::Process(_)) => true,
            _ => false,
        }
    }

    /// 让页面采用当前网站的比例。跳转到其他网站、别的标签改了比例时，由窗口调用。
    pub fn sync_zoom(&mut self) -> bool {
        if !self.visible || !self.zoomable() {
            return false;
        }
        let zoom = self.cookies.zooms().percent(self.url());
        if zoom == self.zoom {
            return false;
        }
        self.zoom = zoom;
        #[cfg(feature = "renderer-process")]
        if let Some(renderer) = &self.renderer {
            let factor = f32::from(zoom) / 100.;
            renderer.send(Job::Zoom(factor));
            self.frames.borrow_mut().set_zoom(factor);
        }
        true
    }
}
