//! 橡皮擦共享页面的命中测试及预测滚动量，选取期间 DomView 隔离网页指针输入。

use std::rc::Rc;

use gpui::prelude::*;
use gpui::{
    Bounds, CursorStyle, HitboxBehavior, MouseButton, MouseMoveEvent, MouseUpEvent, Pixels, Point,
    WeakEntity, Window, canvas, fill, point, px, rgba, size,
};
use verve_dom::{NodeId, Rect, Snapshot};
use verve_webview::{DomReadHandle, OverlayFn};

use super::{Action, BrowserWindow, Section};
use crate::boosts::pick_at;

pub(super) fn overlay(browser: WeakEntity<BrowserWindow>) -> OverlayFn {
    Rc::new(move |read| {
        let browser = browser.clone();
        let read = read.clone();
        canvas(
            |bounds, window, _| window.insert_hitbox(bounds, HitboxBehavior::BlockMouse),
            move |bounds, hitbox, window, _| {
                window.set_cursor_style(CursorStyle::Crosshair, &hitbox);
                highlight(&read, bounds, window);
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
                        let Some(edit) = browser.boost_panel.edit.as_ref() else {
                            return;
                        };
                        if edit.model.section() != Section::Picker || !browser.edit_is_current(edit)
                        {
                            return;
                        }
                        let edit = browser.boost_panel.edit.as_mut().expect("active picker");
                        if picked
                            .as_ref()
                            .is_some_and(|(snapshot, node, _)| edit.model.pick(snapshot, *node))
                        {
                            browser.boost_action(Action::Section(Section::Design), window, cx);
                            browser.preview_boost(cx);
                            window.focus(&browser.boost_panel.focus, cx);
                            cx.notify();
                        } else {
                            browser.toast("Pick an element inside the page body.", cx);
                        }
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

fn element_at(
    read: &DomReadHandle,
    bounds: Bounds<Pixels>,
    point: Point<Pixels>,
) -> Option<(Snapshot, NodeId, Rect)> {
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
    Some((snapshot, node, rect))
}

fn highlight(read: &DomReadHandle, bounds: Bounds<Pixels>, window: &mut Window) {
    let Some((_, _, r)) = element_at(read, bounds, window.mouse_position()) else {
        return;
    };
    let area = Bounds::new(
        point(bounds.left() + px(r.x), bounds.top() + px(r.y)),
        size(px(r.width), px(r.height)),
    );
    window.paint_quad(fill(area.intersect(&bounds), rgba(0xdf467750)));
}
