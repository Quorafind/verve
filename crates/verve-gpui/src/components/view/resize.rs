//! 拖动期间只画预览线。释放时才向主进程和网页提交一次窗口尺寸变化。

use gpui::{CursorStyle, MouseMoveEvent, MouseUpEvent, canvas};
use verve_browser::shell::layout::resize_sidebar;

use super::*;

pub(super) const GRIP: f32 = 6.;

pub(in crate::components) struct Resize {
    dock: Dock,
    offset: f32,
    preview: Config,
}

fn pointer(dock: Dock, x: f32, window: &Window) -> f32 {
    if dock == Dock::Right {
        f32::from(window.viewport_size().width) - x
    } else {
        x
    }
}

impl ChromeRoot {
    pub(super) fn begin_resize(
        &mut self,
        dock: Dock,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(layout) = &self.config else { return };
        if self.modal() || cx.has_active_drag() {
            return;
        }
        let width = match dock {
            Dock::Left => layout.left_width,
            Dock::Right => layout.right_width,
            Dock::Top => return,
        };
        // 保留按下点到分隔条边缘的偏差。仅点击不改变偏好，窄窗缩放时也不跳动。
        self.resizing = Some(Resize {
            dock,
            offset: width - pointer(dock, event.position.x.into(), window),
            preview: layout.clone(),
        });
        self.sync_overlay();
        cx.notify();
    }

    fn sample(&mut self, x: f32, window: &Window, cx: &mut Context<Self>) {
        let Some(drag) = &mut self.resizing else {
            return;
        };
        let width = pointer(drag.dock, x, window) + drag.offset;
        let changed = match drag.dock {
            Dock::Left => resize_sidebar(&mut drag.preview.left_width, width),
            Dock::Right => resize_sidebar(&mut drag.preview.right_width, width),
            Dock::Top => false,
        };
        if changed {
            cx.notify();
        }
    }

    /// 捕获层必须从按下当帧起就存在，快速跨过网页或移出窗口也要收到释放事件。
    pub(super) fn resize_events(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let root = cx.weak_entity();
        canvas(
            |_, _, _| (),
            move |_, _, window, _| {
                let motion = root.clone();
                window.on_mouse_event(move |e: &MouseMoveEvent, phase, window, cx| {
                    if phase.capture()
                        && let Some(root) = motion.upgrade()
                        && root.read(cx).resizing.is_some()
                    {
                        root.update(cx, |root, cx| {
                            if e.pressed_button == Some(MouseButton::Left) {
                                root.sample(e.position.x.into(), window, cx);
                            } else {
                                root.resizing = None;
                                cx.notify();
                            }
                            cx.stop_propagation();
                        });
                    }
                });
                window.on_mouse_event(move |e: &MouseUpEvent, phase, window, cx| {
                    if phase.capture()
                        && e.button == MouseButton::Left
                        && let Some(root) = root.upgrade()
                        && root.read(cx).resizing.is_some()
                    {
                        root.update(cx, |root, cx| {
                            root.sample(e.position.x.into(), window, cx);
                            if let Some(drag) = root.resizing.take() {
                                root.commit(drag.preview, cx);
                            }
                            cx.stop_propagation();
                            cx.notify();
                        });
                    }
                });
            },
        )
        .absolute()
        .size_full()
    }

    pub(super) fn resize_guide(&self, window: &Window, theme: Theme) -> Option<AnyElement> {
        let drag = self.resizing.as_ref()?;
        let size = window.viewport_size();
        let width = f32::from(size.width);
        let frame = drag.preview.resolve((width, size.height.into()));
        let x = match drag.dock {
            Dock::Left => frame.left? - GRIP / 2.,
            Dock::Right => width - frame.right? + GRIP / 2.,
            Dock::Top => return None,
        };
        Some(
            div()
                .absolute()
                .top_0()
                .left_0()
                .size_full()
                .occlude()
                .cursor(CursorStyle::ResizeLeftRight)
                .child(
                    div()
                        .absolute()
                        .left(px(x - 1.))
                        .w(px(2.))
                        .h_full()
                        .bg(rgb(theme.accent)),
                )
                .into_any_element(),
        )
    }
}
