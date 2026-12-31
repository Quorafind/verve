//! 选取共享页面的命中测试及预测滚动量，期间 DomView 隔离网页指针输入。

use std::rc::Rc;

use gpui::prelude::*;
use gpui::{
    App, Bounds, Context, CursorStyle, HitboxBehavior, MouseButton, MouseMoveEvent, MouseUpEvent,
    Pixels, Point, TextAlign, TextRun, WeakEntity, Window, canvas, fill, outline, point, px, rgb,
    rgba, size,
};
use verve_dom::{NodeId, Rect, Snapshot};
use verve_webview::{DomReadHandle, OverlayFn};

use super::{BrowserWindow, Section};
use crate::boosts::{Action, Pick, describe, pick_at};

/// 隐藏与调整外观使用不同颜色，松手前就能看出这次选取的结果。
fn tint(pick: Pick) -> u32 {
    match pick {
        Pick::Hide => 0xdf4677,
        Pick::Style => 0x4c6fff,
    }
}

pub(super) fn overlay(browser: WeakEntity<BrowserWindow>, pick: Pick) -> OverlayFn {
    Rc::new(move |read| {
        let browser = browser.clone();
        let read = read.clone();
        canvas(
            |bounds, window, _| window.insert_hitbox(bounds, HitboxBehavior::BlockMouse),
            move |bounds, hitbox, window, cx| {
                window.set_cursor_style(CursorStyle::Crosshair, &hitbox);
                highlight(&read, bounds, tint(pick), window, cx);
                window.on_mouse_event(move |_: &MouseMoveEvent, phase, window, _| {
                    if phase.bubble() {
                        window.refresh();
                    }
                });
                // 在释放时完成选取，避免同一手势的抬起事件落到原页面。
                window.on_mouse_event(move |event: &MouseUpEvent, phase, window, cx| {
                    // 刷新高亮会重新创建 hitbox，抬起时直接用当前页面的绘制范围判定。
                    if !phase.bubble()
                        || event.button != MouseButton::Left
                        || !bounds.contains(&event.position)
                    {
                        return;
                    }
                    cx.stop_propagation();
                    let picked = element_at(&read, bounds, event.position);
                    let _ = browser.update(cx, |browser, cx| {
                        browser.pick_boost(picked, window, cx);
                    });
                });
            },
        )
        .absolute()
        .top(px(0.))
        .left(px(0.))
        .size_full()
        .into_any_element()
    })
}

impl BrowserWindow {
    fn pick_boost(&mut self, picked: Option<Hit>, window: &mut Window, cx: &mut Context<Self>) {
        let current = (self.boost_panel.edit.as_ref())
            .is_some_and(|edit| edit.model.picking() && self.edit_is_current(edit));
        let Some(edit) = self.boost_panel.edit.as_mut().filter(|_| current) else {
            return;
        };
        let tab = &self.tabs[self.active];
        let result = picked.map_or(Some(false), |(snapshot, node, _, point)| {
            let session = tab.session.borrow();
            (edit.model).pick(&session, tab.profile, &snapshot, node, point)
        });
        if let Some(ok) = result {
            self.finish_boost_pick(ok, window, cx);
        }
    }

    /// 打开 Boosts 并选中页面坐标 `point` 处的元素。没有命中时停留在选取状态，可以重新点选。
    pub(in crate::app) fn style_element_at(
        &mut self,
        [x, y]: [f32; 2],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_boosts(window, cx);
        if !self.boosts_open() {
            return;
        }
        let tab = &self.tabs[self.active];
        let read = tab.view.read(cx).read_handle();
        let (width, height) = tab.last_viewport;
        let area = Bounds::new(Point::default(), size(px(width), px(height)));
        let picked = element_at(&read, area, point(px(x), px(y)));
        self.boost_action(Action::Section(Section::Picker(Pick::Style)), window, cx);
        self.pick_boost(picked, window, cx);
    }

    #[cfg(feature = "renderer-process")]
    pub(super) fn poll_boost_pick(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(edit) = self.boost_panel.edit.as_mut() else {
            return false;
        };
        let tab = &self.tabs[self.active];
        let result = edit.model.poll_pick(&tab.session.borrow(), tab.profile);
        if let Some(ok) = result {
            self.finish_boost_pick(ok, window, cx);
        }
        result.is_some()
    }

    fn finish_boost_pick(&mut self, ok: bool, window: &mut Window, cx: &mut Context<Self>) {
        if ok {
            self.boost_section(Section::Picker(Pick::Hide), cx);
            self.preview_boost(cx);
            window.focus(&self.boost_panel.focus, cx);
            cx.notify();
        } else {
            self.toast("Pick an element inside the page body.", cx);
        }
    }
}

/// 命中的元素、它在页面中的位置和命中点。
type Hit = (Snapshot, NodeId, Rect, [f32; 2]);

fn element_at(read: &DomReadHandle, bounds: Bounds<Pixels>, point: Point<Pixels>) -> Option<Hit> {
    let local = bounds.localize(&point)?;
    let snapshot = read.snapshot()?;
    let viewport = Rect::new(0., 0., bounds.size.width.into(), bounds.size.height.into());
    let (node, rect) = read.with_predicted(|list, offset| {
        pick_at(
            &snapshot,
            list,
            offset,
            viewport,
            [local.x.into(), local.y.into()],
        )
    })??;
    Some((snapshot, node, rect, [local.x.into(), local.y.into()]))
}

fn highlight(
    read: &DomReadHandle,
    bounds: Bounds<Pixels>,
    color: u32,
    window: &mut Window,
    cx: &mut App,
) {
    let Some((snapshot, node, r, _)) = element_at(read, bounds, window.mouse_position()) else {
        return;
    };
    let area = Bounds::new(
        point(bounds.left() + px(r.x), bounds.top() + px(r.y)),
        size(px(r.width), px(r.height)),
    );
    let area = area.intersect(&bounds);
    window.paint_quad(fill(area, rgba(color << 8 | 0x38)));
    window.paint_quad(outline(area, rgb(color), gpui::BorderStyle::Solid));
    let text = describe(&snapshot.dom, node, (r.width, r.height));
    let font_size = px(11.);
    let run = TextRun {
        len: text.len(),
        font: gpui::font(super::panel::MONO),
        color: gpui::white(),
        ..TextRun::default()
    };
    let line = window
        .text_system()
        .shape_line(text.into(), font_size, &[run], None);
    let tag = size(line.width() + px(12.), px(20.));
    // 默认贴在元素上方，靠近页面顶边时放到元素内侧。
    let above = area.top() - tag.height;
    let top = if above >= bounds.top() {
        above
    } else {
        area.top()
    };
    let left = area
        .left()
        .min(bounds.right() - tag.width)
        .max(bounds.left());
    let origin = point(left, top);
    window.paint_quad(fill(Bounds::new(origin, tag), rgb(color)).corner_radii(px(3.)));
    let _ = line.paint(
        origin + point(px(6.), px(3.)),
        px(14.),
        TextAlign::Left,
        None,
        window,
        cx,
    );
}
