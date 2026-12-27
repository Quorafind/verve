//! 将通用页面提交操作交给 GPUI 视图，保留原生滚动预测、输入回显和弹层。

use std::sync::Arc;

use verve_dom::{NodeId, Rect, Snapshot};
use verve_layout::{DisplayList, ImageTable};
use verve_page::VideoFrameTable;
use verve_webview::{DomView, Shown};

use crate::shell::surface::PageSurface;

impl PageSurface for DomView {
    fn published_viewport(&self) -> Option<(f32, f32)> {
        DomView::published_viewport(self)
    }

    fn set_page(
        &mut self,
        snapshot: Snapshot,
        caret: Option<Rect>,
        applied: u64,
        gliding: &[NodeId],
    ) -> bool {
        DomView::set_page(self, snapshot, (caret, applied, gliding))
    }

    fn ack_frame(&mut self, applied: u64, gliding: &[NodeId]) -> bool {
        DomView::ack_frame(self, applied, gliding)
    }

    fn show_list(&mut self, list: Arc<DisplayList>) -> bool {
        self.show(list) != Shown::Unchanged
    }

    fn show_images(&mut self, images: Arc<ImageTable>) -> bool {
        DomView::show_images(self, images)
    }

    fn show_videos(&mut self, videos: Arc<VideoFrameTable>) -> bool {
        DomView::show_videos(self, videos)
    }

    fn open_popup(&mut self, select: NodeId) -> bool {
        DomView::open_popup(self, select)
    }
}
