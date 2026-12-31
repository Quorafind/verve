//! 只在原文档的页面坐标中选取。抬起时重新命中，避免将手势透传给网页。

use rune::{Color, Cursor, Drag, El, Phase, PointerButton, TextStyle, Tx, el, row};
use verve_browser::boosts::{Action, Pick, Section, describe, pick_at};
use verve_browser::shell::tabs::TabInfo;
use verve_browser::shell::theme::BrowserTheme as Theme;
use verve_dom::{NodeId, Rect};

use super::{super::view::label, Browser};

fn element(s: &Browser, point: [f32; 2]) -> Option<(NodeId, Rect)> {
    if !s.current_edit()?.model.picking() || !s.page_ready() {
        return None;
    }
    let surface = &s.current().surface;
    let (w, h) = surface.published_viewport()?;
    let viewport = Rect::new(0., 0., w, h);
    if !verve_webview::plan::viewport_contains([w, h], surface.viewport_corners, point) {
        return None;
    }
    let (node, area) = pick_at(
        surface.snapshot.as_ref()?,
        surface.list.as_deref()?,
        &|_| None,
        viewport,
        point,
    )?;
    Some((node, area.intersection(&viewport)?))
}

fn drag(s: &mut Browser, d: &mut Drag, tx: &mut Tx) {
    if d.phase != Phase::Up || d.cancelled() || tx.button() != PointerButton::Primary {
        return;
    }
    s.pick_boost_at([d.x, d.y]);
}

impl Browser {
    fn pick_boost_at(&mut self, point: [f32; 2]) {
        let Some((node, _)) = element(self, point) else {
            self.toast("Pick an element inside the page body.");
            return;
        };
        let tab = &self.tabs[self.active];
        let (Some(edit), Some(snapshot)) = (&mut self.boosts.edit, &tab.surface.snapshot) else {
            return;
        };
        if let Some(ok) = (edit.model).pick(&tab.session, tab.meta().profile, snapshot, node, point)
        {
            self.finish_boost_pick(ok);
        }
    }

    /// 打开 Boosts 并选中页面坐标 `point` 处的元素。没有命中时停留在选取状态，可以重新点选。
    pub(crate) fn style_element_at(&mut self, point: [f32; 2], tx: &mut Tx) {
        self.open_boosts();
        if self.boosts_open() {
            self.boost_action(Action::Section(Section::Picker(Pick::Style)), tx);
            self.pick_boost_at(point);
        }
    }

    #[cfg(feature = "renderer-process")]
    pub(super) fn poll_boost_pick(&mut self) -> bool {
        let Some(edit) = self.boosts.edit.as_mut() else {
            return false;
        };
        let tab = &self.tabs[self.active];
        let result = edit.model.poll_pick(&tab.session, tab.meta().profile);
        if let Some(ok) = result {
            self.finish_boost_pick(ok);
        }
        result.is_some()
    }

    fn finish_boost_pick(&mut self, ok: bool) {
        if ok {
            if let Some(edit) = self.boosts.edit.as_mut() {
                edit.pointer = None;
                edit.sync_field();
            }
            self.boosts.field_epoch = self.boosts.field_epoch.wrapping_add(1);
            self.preview_boost();
        } else {
            self.toast("Pick an element inside the page body.");
        }
    }
}

pub(crate) fn picker(s: &Browser, _: Theme) -> Option<El> {
    let edit = s.current_edit()?;
    let Section::Picker(pick) = edit.model.section() else {
        return None;
    };
    // 隐藏与调整外观使用不同颜色，松手前就能看出这次选取的结果。
    let tint = match pick {
        Pick::Hide => 0xdf4677,
        Pick::Style => 0x4c6fff,
    };
    let mut layer = el()
        .key("boosts-picker")
        .absolute(0., 0.)
        .w_full()
        .h_full()
        .hit()
        .cursor(Cursor::Crosshair)
        .on_pointer_move_local(|s: &mut Browser, event, _| {
            if let Some(edit) = &mut s.boosts.edit {
                edit.pointer = Some([event.x, event.y]);
            }
        })
        .on_hover_change(|s: &mut Browser, inside, _| {
            if !inside && let Some(edit) = &mut s.boosts.edit {
                edit.pointer = None;
            }
        })
        .on_drag(drag);
    if let Some((node, area)) = edit.pointer.and_then(|point| element(s, point)) {
        layer = layer.child(
            el().absolute(area.x, area.y)
                .size(area.width, area.height)
                .fill(Color::srgb(tint).alpha(0.22))
                .border(1., Color::srgb(tint)),
        );
        if let Some(snapshot) = &s.current().surface.snapshot {
            let text = describe(&snapshot.dom, node, (area.width, area.height));
            // 默认贴在元素上方，靠近页面顶边时放到元素内侧。
            let top = if area.y >= 20. { area.y - 20. } else { area.y };
            layer = layer.child(
                row()
                    .absolute(area.x, top)
                    .h(20.)
                    .px(6.)
                    .center_y()
                    .radius(3.)
                    .fill(Color::srgb(tint))
                    .child(label(text, 11., 500., 0xffffff).font(TextStyle::new(11., 500.).mono())),
            );
        }
    }
    Some(layer)
}
