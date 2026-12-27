//! 只在原文档的页面坐标中选取。抬起时重新命中，避免将手势透传给网页。

use rune::{Color, Cursor, Drag, El, Phase, PointerButton, Tx, el};
use verve_browser::boosts::{Action, Section, pick_at};
use verve_browser::shell::theme::BrowserTheme as Theme;
use verve_dom::{NodeId, Rect};

use super::Browser;

fn element(s: &Browser, point: [f32; 2]) -> Option<(NodeId, Rect)> {
    if s.current_edit()?.model.section() != Section::Picker || !s.page_ready() {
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
    let Some((node, _)) = element(s, [d.x, d.y]) else {
        s.toast("Pick an element inside the page body.");
        return;
    };
    if let (Some(edit), Some(snapshot)) = (&mut s.boosts.edit, &s.tabs[s.active].surface.snapshot)
        && edit.model.pick(snapshot, node)
    {
        s.boost_action(Action::Section(Section::Design), tx);
        s.preview_boost();
    } else {
        s.toast("Pick an element inside the page body.");
    }
}

pub(crate) fn picker(s: &Browser, _: Theme) -> Option<El> {
    let edit = s.current_edit()?;
    if edit.model.section() != Section::Picker {
        return None;
    }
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
    if let Some((_, area)) = edit.pointer.and_then(|point| element(s, point)) {
        layer = layer.child(
            el().absolute(area.x, area.y)
                .size(area.width, area.height)
                .fill(Color::srgb(0xdf4677).alpha(0.31)),
        );
    }
    Some(layer)
}
