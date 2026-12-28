//! 将页面线程发布的增量帧提交给宿主。帧调度、窗口通知与输入法平台调用由宿主负责。

use std::sync::Arc;
use std::time::Instant;

use verve_dom::{NodeId, Rect, Snapshot, img_trace};
use verve_layout::{DisplayList, ImageTable};
use verve_page::{PageView, VideoFrameTable};

use crate::geometry::{FrameSource, PresentedPage};

/// 宿主只接收本次发布的内容。没有新清单时保留上一份，图片和视频可单独更新。
/// 除 `published_viewport` 外，各方法返回此次提交是否需要重绘。
pub trait PageSurface {
    fn published_viewport(&self) -> Option<(f32, f32)>;

    /// 返回 true 时宿主还应通知平台输入法重新读取候选框位置。
    fn set_page(
        &mut self,
        snapshot: Snapshot,
        caret: Option<Rect>,
        applied: u64,
        gliding: &[NodeId],
    ) -> bool;

    /// 没有新快照时仍需确认作业，以便宿主撤销提前显示的滚动或输入回显。
    fn ack_frame(&mut self, _applied: u64, _gliding: &[NodeId]) -> bool {
        false
    }

    fn show_list(&mut self, list: Arc<DisplayList>) -> bool;
    fn show_images(&mut self, images: Arc<ImageTable>) -> bool;
    fn show_videos(&mut self, videos: Arc<VideoFrameTable>) -> bool;
    fn open_popup(&mut self, select: NodeId) -> bool;
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Presentation {
    pub redraw: bool,
    /// 宿主控件、输入法和确认状态可单独刷新，不必重新栅格化网页。
    pub content_changed: bool,
    /// 静态页面可能只更新布局尺寸，宿主仍需结束缩放预览并恢复输入。
    pub viewport_changed: bool,
    pub ime_changed: bool,
}

/// 依次提交文档或作业确认、绘制清单、媒体资源和弹层请求。
/// 启用直通视频时，宿主通过独立通道提交最新帧，不能被较旧的页面帧覆盖。
pub fn present(
    surface: &mut impl PageSurface,
    page_view: PageView,
    direct_videos: bool,
) -> Presentation {
    let previous_viewport = surface.published_viewport();
    let trace = img_trace::enabled();
    let t0 = trace.then(Instant::now);
    let has_update = page_view.update.is_some();
    let mut ime_changed = false;
    let mut redraw = if let Some(update) = page_view.update {
        ime_changed = surface.set_page(
            update.snapshot,
            page_view.ime_rect,
            page_view.applied,
            &page_view.gliding,
        );
        ime_changed
    } else {
        surface.ack_frame(page_view.applied, &page_view.gliding)
    };
    let t1 = trace.then(Instant::now);
    let list_shown = page_view
        .display_list
        .is_some_and(|list| surface.show_list(list));
    let t2 = trace.then(Instant::now);
    let image_count = page_view.images.len();
    let images_changed = surface.show_images(page_view.images);
    let videos_changed = !direct_videos && surface.show_videos(page_view.videos);
    let content_changed = list_shown || images_changed || videos_changed;
    redraw |= content_changed;
    if let Some(select) = page_view.open_select {
        redraw |= surface.open_popup(select);
    }
    if let (Some(t0), Some(t1), Some(t2)) = (t0, t1, t2)
        && (has_update || list_shown || images_changed)
    {
        img_trace::log(
            "VIEW",
            format_args!(
                "page_ms={:.2} list_ms={:.2} imgs_ms={:.2} upd={} list={} imgs_chg={} imgs_n={} redraw={}",
                (t1 - t0).as_secs_f64() * 1000.0,
                (t2 - t1).as_secs_f64() * 1000.0,
                t2.elapsed().as_secs_f64() * 1000.0,
                u8::from(has_update),
                u8::from(list_shown),
                u8::from(images_changed),
                image_count,
                u8::from(redraw),
            ),
        );
    }
    Presentation {
        redraw,
        content_changed,
        viewport_changed: previous_viewport != surface.published_viewport(),
        ime_changed,
    }
}

/// 软件绘制宿主的当前文档。每个标签独立持有，切换文档后应重置，避免复用旧节点。
/// 图片与清单共享页面发布的资源，只有真正绘制时才需要分配像素缓冲区。
#[derive(Default)]
pub struct SoftwareSurface {
    pub snapshot: Option<Snapshot>,
    pub list: Option<Arc<DisplayList>>,
    pub images: Arc<ImageTable>,
    pub videos: Arc<VideoFrameTable>,
    pub ime_rect: Option<Rect>,
    /// 待宿主消费的选择框请求。读取后用 `take()` 清除。
    pub open_select: Option<NodeId>,
    pub viewport_corners: [f32; 4],
    pub pointer_blocked: bool,
    window_origin: [f32; 2],
}

impl SoftwareSurface {
    /// 清除上一代文档的内容，保留宿主的窗口位置和圆角。同尺寸导航未必触发布局回调。
    pub fn clear_document(&mut self) {
        *self = Self {
            window_origin: self.window_origin,
            viewport_corners: self.viewport_corners,
            ..Self::default()
        };
    }
    pub fn set_window_origin(&mut self, origin: [f32; 2]) {
        self.window_origin = origin;
    }

    pub fn published_viewport(&self) -> Option<(f32, f32)> {
        self.snapshot.as_ref().map(|s| s.viewport)
    }

    /// 页面局部逻辑像素。命中时使用当前清单自己的滚动偏移。
    pub fn hit(&self, x: f32, y: f32) -> Option<NodeId> {
        let viewport = self.published_viewport()?.into();
        if self.pointer_blocked
            || !verve_webview::plan::viewport_contains(viewport, self.viewport_corners, [x, y])
        {
            return None;
        }
        self.list.as_ref()?.hit_test(x, y, &|_| None)
    }

    /// 接收直通视频的完整帧表。帧序号不变时无需重新绘制或比较像素。
    pub fn show_videos(&mut self, videos: Arc<VideoFrameTable>) -> bool {
        if Arc::ptr_eq(&self.videos, &videos) || self.videos.same_seqs(&videos) {
            return false;
        }
        self.videos = videos;
        true
    }
}

impl PageSurface for SoftwareSurface {
    fn published_viewport(&self) -> Option<(f32, f32)> {
        SoftwareSurface::published_viewport(self)
    }

    fn set_page(
        &mut self,
        snapshot: Snapshot,
        caret: Option<Rect>,
        _applied: u64,
        _gliding: &[NodeId],
    ) -> bool {
        let changed = self.ime_rect != caret
            || self
                .snapshot
                .as_ref()
                .is_none_or(|old| old.dom.focused != snapshot.dom.focused);
        self.ime_rect = caret;
        self.snapshot = Some(snapshot.without_media_payloads());
        changed
    }

    fn show_list(&mut self, list: Arc<DisplayList>) -> bool {
        if self
            .list
            .as_ref()
            .is_some_and(|old| old.revision == list.revision)
        {
            return false;
        }
        self.list = Some(list);
        true
    }

    fn show_images(&mut self, images: Arc<ImageTable>) -> bool {
        if Arc::ptr_eq(&self.images, &images) {
            return false;
        }
        self.images = images;
        true
    }

    fn show_videos(&mut self, videos: Arc<VideoFrameTable>) -> bool {
        SoftwareSurface::show_videos(self, videos)
    }

    fn open_popup(&mut self, select: NodeId) -> bool {
        self.open_select.replace(select) != Some(select)
    }
}

impl FrameSource for SoftwareSurface {
    fn presented_page(&self) -> Option<PresentedPage> {
        let snapshot = self.snapshot.as_ref()?;
        Some(PresentedPage {
            list: self.list.clone()?,
            snapshot: snapshot.clone(),
            viewport: snapshot.viewport.into(),
            viewport_corners: self.viewport_corners,
            window_origin: self.window_origin,
            blocked: self.pointer_blocked,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use verve_layout::{Cursor, PaintItem};
    use verve_page::VideoFrame;

    fn acknowledgement(surface: &SoftwareSurface) -> PageView {
        PageView {
            applied: 1,
            update: None,
            wants_frame: false,
            gliding: vec![],
            ime_rect: None,
            drop_effect: None,
            display_list: None,
            images: surface.images.clone(),
            videos: surface.videos.clone(),
            open_select: None,
        }
    }

    #[test]
    fn snapshot_only_resize_updates_hits_and_keeps_the_previous_list() {
        const STACK: usize = 16 << 20;
        let (first, resized) = std::thread::Builder::new()
            .stack_size(STACK)
            .spawn(|| {
                verve::set_thread_stack(STACK);
                let mut runtime = verve::Runtime::new();
                let document = verve_dom::install(
                    &mut runtime,
                    verve_dom::Options {
                        viewport: (120., 80.),
                        ..Default::default()
                    },
                )
                .expect("install DOM");
                let first = document.update();
                document.set_viewport(&mut runtime, 60., 80.);
                (first, document.update())
            })
            .expect("page thread")
            .join()
            .expect("snapshots");

        let mut surface = SoftwareSurface::default();
        assert!(surface.presented_page().is_none());
        let node = first.snapshot.dom.body;
        let list = Arc::new(DisplayList {
            revision: 10,
            items: vec![PaintItem::Hitbox {
                node,
                bounds: Rect::new(0., 0., 120., 80.),
                cursor: Cursor::Auto,
                app_region: None,
            }]
            .into(),
            ..Default::default()
        });
        let caret = Some(Rect::new(12., 15., 1., 20.));
        let mut view = acknowledgement(&surface);
        view.update = Some(first);
        view.display_list = Some(list.clone());
        view.ime_rect = caret;
        let shown = present(&mut surface, view, false);
        assert!(
            shown.redraw && shown.content_changed && shown.ime_changed && shown.viewport_changed
        );
        assert_eq!(surface.hit(70., 10.), Some(node));

        let mut ack = acknowledgement(&surface);
        ack.display_list = Some(Arc::new(DisplayList {
            revision: list.revision,
            ..Default::default()
        }));
        assert_eq!(present(&mut surface, ack, false), Presentation::default());
        assert_eq!(surface.ime_rect, caret);
        let mut popup = acknowledgement(&surface);
        popup.open_select = Some(node);
        let shown = present(&mut surface, popup, false);
        assert!(shown.redraw && !shown.content_changed);
        assert_eq!(surface.open_select.take(), Some(node));
        let mut resize = acknowledgement(&surface);
        resize.update = Some(resized);
        resize.ime_rect = caret;
        let shown = present(&mut surface, resize, false);
        assert!(shown.viewport_changed && !shown.redraw && !shown.ime_changed);
        assert_eq!(surface.hit(70., 10.), None);
        surface.set_window_origin([100., 50.]);
        surface.viewport_corners = [10.; 4];
        assert!(surface.hit(1., 1.).is_none());
        assert_eq!(surface.hit(20., 10.), Some(node));
        surface.pointer_blocked = true;
        assert!(surface.hit(20., 10.).is_none());
        let page = surface.presented_page().expect("complete frame");
        assert!(page.blocked && Arc::ptr_eq(&page.list, &list));
        assert_eq!(page.viewport, [60., 80.]);
        assert_eq!(page.window_origin, [100., 50.]);
    }

    #[test]
    fn same_size_navigation_keeps_host_geometry_but_drops_the_previous_document() {
        let mut surface = SoftwareSurface::default();
        surface.set_window_origin([22., 14.]);
        surface.viewport_corners = [5.; 4];
        surface.pointer_blocked = true;
        surface.open_select = Some(5);
        surface.videos = video(1);
        surface.clear_document();
        assert_eq!(surface.window_origin, [22., 14.]);
        assert_eq!(surface.viewport_corners, [5.; 4]);
        assert!(surface.open_select.is_none() && !surface.pointer_blocked);
        assert!(surface.videos.is_empty());
    }

    fn video(seq: u64) -> Arc<VideoFrameTable> {
        let frame = VideoFrame {
            seq,
            width: 1,
            height: 1,
            pixels: Arc::new(vec![0, 0, 255, 255]),
        };
        Arc::new(VideoFrameTable::new([(2, Arc::new(frame))].into()))
    }

    #[test]
    fn direct_video_survives_older_page_frames_while_other_resources_advance() {
        let mut surface = SoftwareSurface::default();
        let newest = video(4);
        assert!(surface.show_videos(newest.clone()));
        assert!(!surface.show_videos(video(4)));
        let images = Arc::new(ImageTable::default());
        let mut older = acknowledgement(&surface);
        older.videos = video(3);
        older.images = images.clone();
        older.open_select = Some(9);
        let shown = present(&mut surface, older, true);
        assert!(
            shown.redraw && shown.content_changed && !shown.viewport_changed && !shown.ime_changed
        );
        assert!(Arc::ptr_eq(&surface.videos, &newest));
        assert!(Arc::ptr_eq(&surface.images, &images));
        assert_eq!(surface.open_select.take(), Some(9));

        let mut ordinary = acknowledgement(&surface);
        ordinary.videos = video(5);
        assert!(present(&mut surface, ordinary, false).redraw);
        assert_eq!(surface.videos.get(2).expect("video").seq, 5);
        assert!(surface.show_videos(Arc::default()));
        assert!(surface.videos.is_empty());
    }
}
