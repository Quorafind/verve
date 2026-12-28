//! 分隔线即两栏真实边缘。拖动时仅改变宿主裁剪，保留网页绘制计划和已上传的纹理。
//! 释放指针时再把最终视口提交给网页，避免 JS resize 事件和背景栅格化阻塞输入。
use gpui::prelude::*;
use gpui::{
    AnyElement, Context, CursorStyle, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
    Window, canvas, div, px, rgb, rgba,
};

use super::{BrowserTab, BrowserWindow, Dock};
use crate::shell::layout::resize_sidebar;
pub(super) use crate::shell::panes::PaneDrag;
use crate::shell::panes::layout_ready;
use crate::ui::theme::BrowserTheme;
use crate::workspace::Split;

pub(super) struct SidebarDrag {
    pub(super) dock: Dock,
    pub(super) width: f32,
    initial_width: f32,
    offset: f32,
}

impl SidebarDrag {
    pub(super) fn begin(dock: Dock, width: f32, event: &MouseDownEvent, window: &Window) -> Self {
        let position = Self::from_edge(dock, event.position.x.into(), window);
        Self {
            dock,
            width,
            initial_width: width,
            offset: position - width,
        }
    }

    fn from_edge(dock: Dock, x: f32, window: &Window) -> f32 {
        if dock == Dock::Right {
            f32::from(window.viewport_size().width) - x
        } else {
            x
        }
    }

    fn sample(&mut self, x: f32, window: &Window) -> bool {
        let width = Self::from_edge(self.dock, x, window) - self.offset;
        resize_sidebar(&mut self.width, width)
    }
}

/// 延展页面画布底色。首个覆盖视口的背景框来自 HTML 或 body 的画布传播。
fn page_canvas(
    view: &verve_webview::DomView,
    width: f32,
    height: f32,
    fallback: u32,
) -> gpui::Rgba {
    let base = view.background().unwrap_or_else(|| rgb(fallback));
    if let Some(list) = view.list()
        && let Some(verve_layout::PaintItem::Box(item)) = list.items.first()
        && item.bounds.x <= 0.
        && item.bounds.y <= 0.
        && item.bounds.width >= width - 1.
        && item.bounds.height >= height - 1.
    {
        let [r, g, b, a] = item.background_color;
        return base.blend(gpui::Rgba { r, g, b, a });
    }
    base
}

impl BrowserTab {
    /// 页面布局必须对应最后一次提交。GPUI 对起、止边各自取整，绘制尺寸与
    /// CSS 视口最多相差一个设备像素，125% 缩放时不能直接比较浮点数。
    pub(super) fn layout_ready(&self, scale: f32, cx: &Context<BrowserWindow>) -> bool {
        if self.settings.is_some() {
            return false;
        }
        let dom = self.view.read(cx);
        layout_ready(
            self.last_viewport,
            dom.published_viewport(),
            dom.viewport(),
            scale,
        )
    }
}

impl BrowserWindow {
    fn pane_pointer(&self, window_x: f32, window: &Window) -> f32 {
        window_x - self.window_layout(window).content_origin().0
    }

    pub(super) fn begin_split_resize(
        &mut self,
        at: usize,
        event: &MouseDownEvent,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let split = &self.workspace.current().split;
        let Some(drag) = PaneDrag::begin(
            split,
            at,
            self.expected_viewport(window).0,
            window.scale_factor(),
            self.pane_pointer(event.position.x.into(), window),
            event.click_count == 2,
        ) else {
            return;
        };
        self.resizing_pane = Some(drag);
        cx.notify();
    }

    fn resize_motion(&mut self, e: &MouseMoveEvent, window: &mut Window, cx: &mut Context<Self>) {
        if !self.dragging_resize() {
            return;
        }
        cx.stop_propagation();
        let x = f32::from(e.position.x);
        if e.pressed_button != Some(MouseButton::Left) {
            self.finish_resize(None, false, window, cx);
        } else if let Some(drag) = &mut self.resizing_sidebar {
            if drag.sample(x, window) {
                cx.notify();
            }
        } else {
            let pointer = self.pane_pointer(x, window);
            if self
                .resizing_pane
                .as_mut()
                .is_some_and(|drag| drag.sample(pointer))
            {
                cx.notify();
            }
        }
    }

    pub(super) fn update_pane_widths(&mut self, window: &Window) {
        if self.resizing_pane.is_none() {
            return;
        }
        let width = self.expected_viewport(window).0;
        if let Some(drag) = &mut self.resizing_pane {
            drag.apply(&mut self.workspace.current_mut().split, width);
        }
    }

    pub(super) fn finish_resize(
        &mut self,
        x: Option<f32>,
        cancel: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if !self.dragging_resize() {
            return;
        }
        if let Some(mut drag) = self.resizing_sidebar.take() {
            if let Some(x) = x {
                drag.sample(x, window);
            }
            // 窄窗里的实际宽度可能小于偏好值。仅按下再放开不能覆盖原值。
            if !cancel && drag.width != drag.initial_width {
                let mut config = self.saved_component_config();
                match drag.dock {
                    Dock::Left => {
                        self.sidebar_width = drag.width;
                        config.left_width = drag.width;
                    }
                    Dock::Right => config.right_width = drag.width,
                    Dock::Top => {}
                }
                self.workspace.set_component_config(config);
            }
            self.sync_active_viewport(window, cx);
        }
        if let Some(drag) = self.resizing_pane.take() {
            let pointer = x.map(|x| self.pane_pointer(x, window));
            let width = self.expected_viewport(window).0;
            let split = &mut self.workspace.current_mut().split;
            if cancel {
                drag.cancel(split);
            } else {
                drag.finish(split, width, pointer);
            }
            self.sync_active_viewport(window, cx);
        }
        self.persist_workspace();
        cx.notify();
    }

    pub(super) fn pane_surface(
        &self,
        index: usize,
        width: f32,
        theme: BrowserTheme,
        cx: &Context<Self>,
    ) -> AnyElement {
        let tab = &self.tabs[index];
        let view = tab.view.clone();
        // 窗口、侧栏和分栏都会改变视口。新布局尚未返回时沿用已发布尺寸，
        // 避免用每个中间尺寸反复为同一份旧列表重建绘制计划和裁剪纹理。
        let (w, h) = view
            .read(cx)
            .published_viewport()
            .filter(|&(w, h)| w > 0. && h > 0.)
            .unwrap_or(tab.last_viewport);
        let dragging = self.resizing_sidebar.is_some()
            || (self.resizing_pane.is_some() && self.split_active());
        if !dragging && (w, h) == tab.last_viewport {
            return view.into_any_element();
        }
        let canvas = page_canvas(view.read(cx), w, h, theme.page);
        let offset = if tab.session.borrow().url() == crate::url_bar::START_URL {
            ((width - w) * 0.5).round()
        } else {
            0.
        };
        // 已发布的旧布局只能用于预览。新布局可能已在网页线程改变了点击目标。
        let content = view.read(cx).resize_preview();
        // GPUI 的 cached 子树按原点、尺寸和裁剪区失效。这里只改变外层的
        // 矩形，原始网页保持布局尺寸，复用 WebView 内部已有的绘制计划。
        div()
            .relative()
            .w_full()
            .flex_1()
            .min_h(px(0.))
            .overflow_hidden()
            .bg(canvas)
            .child(
                div()
                    .absolute()
                    .top_0()
                    .left(px(offset))
                    .w(px(w))
                    .h(px(h))
                    .child(content),
            )
            .into_any_element()
    }

    /// 原生窗口捕获允许指针离开客户区，普通 div 的悬停监听会漏掉这些移动。
    /// 从按下后的首个事件开始就要拦截，不能等遮罩的第一帧绘制完毕。
    pub(super) fn resize_events(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let root = cx.weak_entity();
        canvas(
            |_, _, _| (),
            move |_, _, window, _| {
                let motion = root.clone();
                window.on_mouse_event(move |e: &MouseMoveEvent, phase, window, cx| {
                    if !phase.capture() {
                        return;
                    }
                    let Some(browser) = motion.upgrade() else {
                        return;
                    };
                    if browser.read(cx).dragging_resize() {
                        browser.update(cx, |b, cx| b.resize_motion(e, window, cx));
                    }
                });
                window.on_mouse_event(move |e: &MouseUpEvent, phase, window, cx| {
                    if !phase.capture() || e.button != MouseButton::Left {
                        return;
                    }
                    let Some(browser) = root.upgrade() else {
                        return;
                    };
                    if browser.read(cx).dragging_resize() {
                        browser.update(cx, |b, cx| {
                            b.finish_resize(Some(f32::from(e.position.x)), false, window, cx);
                            cx.stop_propagation();
                        });
                    }
                });
            },
        )
        .absolute()
        .size_full()
    }

    pub(super) fn dragging_resize(&self) -> bool {
        self.resizing_sidebar.is_some() || self.resizing_pane.is_some()
    }

    pub(super) fn resize_layer(&self, window: &Window, theme: BrowserTheme) -> Option<AnyElement> {
        if !self.dragging_resize() {
            return None;
        }
        let mut layer = div()
            .id("resize-interaction")
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .occlude()
            .cursor(CursorStyle::ResizeLeftRight);
        if let Some(drag) = &self.resizing_pane {
            let (width, height) = self.expected_viewport(window);
            let split = &self.workspace.current().split;
            let at = drag.divider();
            let (left, top) = self.window_layout(window).content_origin();
            let x = left + split.edge(at, width, window.scale_factor()) + Split::GAP * 0.5;
            let pct = (split.panes.get(at)?.weight * 100.).round() as u32;
            layer = layer
                .child(
                    div()
                        .absolute()
                        .left(px(x - 4.))
                        .top(px(top))
                        .h(px(height))
                        .w(px(8.))
                        .bg(rgba((theme.accent << 8) | 0x26)),
                )
                .child(
                    div()
                        .absolute()
                        .left(px(x - 1.))
                        .top(px(top))
                        .h(px(height))
                        .w(px(2.))
                        .bg(rgb(theme.accent)),
                )
                .child(
                    div()
                        .absolute()
                        .left(px(x - 25.))
                        .top(px(top + 9.))
                        .w(px(50.))
                        .h(px(24.))
                        .flex()
                        .justify_center()
                        .items_center()
                        .rounded(px(8.))
                        .bg(rgb(theme.tab_active))
                        .shadow_md()
                        .text_color(rgb(theme.accent))
                        .text_size(px(12.))
                        .child(format!("{pct}%")),
                );
        }
        Some(layer.into_any_element())
    }
}
