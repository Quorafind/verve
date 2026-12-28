//! 页面给出本地坐标，系统窗口接收客户区坐标。保留原始区域，改变布局时
//! 即使网页没有发布新绘制清单，也能立即更新系统标题栏命中。

use std::cell::{Cell, RefCell};

use verve_dom::Rect;
use verve_webview::{AppRegion, drag_area_without};

pub(crate) struct DragAreas {
    regions: RefCell<Vec<AppRegion>>,
    popup: Cell<Option<Rect>>,
    publish: Box<dyn Fn(Vec<Rect>)>,
    #[cfg(feature = "browser-components")]
    page: Cell<Option<Rect>>,
    #[cfg(feature = "browser-components")]
    blocked: Cell<bool>,
}

impl DragAreas {
    pub fn new(publish: impl Fn(Vec<Rect>) + 'static) -> Self {
        Self {
            regions: RefCell::default(),
            popup: Cell::default(),
            publish: Box::new(publish),
            #[cfg(feature = "browser-components")]
            page: Cell::default(),
            #[cfg(feature = "browser-components")]
            blocked: Cell::default(),
        }
    }

    pub fn replace(&self, regions: Vec<AppRegion>) {
        self.regions.replace(regions);
        self.refresh();
    }

    pub fn popup(&self, popup: Option<Rect>) {
        if self.popup.replace(popup) != popup {
            self.refresh();
        }
    }

    #[cfg(feature = "browser-components")]
    pub fn place(&self, page: Option<Rect>) {
        if self.page.replace(page) != page && !self.regions.borrow().is_empty() {
            self.refresh();
        }
    }

    #[cfg(feature = "browser-components")]
    pub fn block(&self, blocked: bool) {
        if self.blocked.replace(blocked) != blocked && !self.regions.borrow().is_empty() {
            self.refresh();
        }
    }

    fn refresh(&self) {
        #[cfg(feature = "browser-components")]
        if self.blocked.get() {
            (self.publish)(Vec::new());
            return;
        }
        let area = drag_area_without(&self.regions.borrow(), self.popup.get());
        #[cfg(feature = "browser-components")]
        let area = if let Some(page) = self.page.get() {
            area.into_iter()
                .filter_map(|piece| verve_webview::project_drag_rect(piece, page))
                .collect()
        } else {
            area
        };
        (self.publish)(area);
    }
}

#[cfg(all(test, feature = "browser-components"))]
mod tests;
