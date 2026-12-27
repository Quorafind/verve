//! 拖动中预览宿主分栏宽度；松开时一次性提交各页面的真实尺寸。

use rune::{Color, Cursor, Drag, El, Phase, el};
use verve_browser::shell::panes::PaneDrag;
use verve_browser::workspace::{Space, Split};

use super::{Browser, Theme, view};

pub(super) struct Resize {
    space: u64,
    profile: u64,
    drag: PaneDrag,
}

impl Resize {
    // 关闭或切换标签后到达的旧事件，不得修改新分屏或恢复已关闭的页面。
    fn matches(&self, space: &Space) -> bool {
        self.space == space.id
            && self.profile == space.profile
            && self.drag.original().panes.iter().map(|p| p.id).eq(space
                .split
                .panes
                .iter()
                .map(|p| p.id))
    }
}

impl Browser {
    pub(crate) fn cancel_pane_drag(&mut self) -> bool {
        let Some(resize) = self.panes.drag.take() else {
            return false;
        };
        if let Some(space) = self.workspace.spaces.iter_mut().find(|s| resize.matches(s)) {
            resize.drag.cancel(&mut space.split);
        }
        self.refresh_visibility();
        self.persist_workspace();
        true
    }

    fn resize_panes(&mut self, at: usize, width: f32, scale: f32, event: &mut Drag) {
        if event.phase == Phase::Down {
            if !self.model().split_active() || self.model().peek_parent().is_some() {
                return;
            }
            let space = self.workspace.current();
            // 分隔线本身也在移动，局部坐标会随布局变化。使用按下时的边缘和窗口累计位移。
            event.data = space.split.edge(at, width, scale);
            self.panes.drag = PaneDrag::begin(
                &space.split,
                at,
                width,
                scale,
                event.data,
                event.clicks == 2,
            )
            .map(|drag| Resize {
                space: space.id,
                profile: space.profile,
                drag,
            });
            return;
        }
        let Some(resize) = &self.panes.drag else {
            return;
        };
        if event.cancelled()
            || !resize.matches(self.workspace.current())
            || resize.drag.divider() != at
            || !self.model().split_active()
        {
            self.cancel_pane_drag();
            return;
        }
        let pointer = event.data + event.dx;
        let split = &mut self.workspace.current_mut().split;
        if event.phase == Phase::Move {
            if let Some(resize) = &mut self.panes.drag
                && resize.drag.sample(pointer)
            {
                resize.drag.apply(split, width);
            }
        } else if let Some(resize) = self.panes.drag.take() {
            resize.drag.finish(split, width, Some(pointer));
            self.refresh_visibility();
            self.persist_workspace();
        }
    }
}

pub(super) fn divider(s: &Browser, t: Theme, at: usize, width: f32, scale: f32) -> El {
    let dragging = s
        .panes
        .drag
        .as_ref()
        .is_some_and(|d| d.drag.divider() == at);
    el().key(format!("divider-{at}"))
        .role("separator")
        .label("Resize panes")
        .w(Split::GAP)
        .h_full()
        .center()
        .cursor(Cursor::ResizeColumn)
        .hit()
        .fill(Color::srgb(if dragging { t.tab_hover } else { t.chrome }))
        .hover(Color::srgb(t.tab_hover))
        .on_drag(move |b: &mut Browser, d, _| b.resize_panes(at, width, scale, d))
        .child(
            el().w(2.)
                .h(if dragging { 64. } else { 34. })
                .radius(1.)
                .fill(Color::srgb(if dragging { t.accent } else { t.muted })),
        )
}

pub(super) fn indicator(s: &Browser, t: Theme, width: f32, scale: f32) -> Option<El> {
    let resize = s.panes.drag.as_ref()?;
    let space = s.workspace.current();
    if !resize.matches(space) || !s.model().split_active() {
        return None;
    }
    let at = resize.drag.divider();
    let percent = space.split.panes.get(at)?.weight * 100.;
    let x = space.split.edge(at, width, scale) + Split::GAP / 2.;
    Some(
        el().key("pane-percentage")
            .absolute((x - 25.).clamp(0., (width - 50.).max(0.)), 9.)
            .size(50., 24.)
            .radius(8.)
            .fill(Color::srgb(t.tab_active))
            .shadow(1., 5., Color::BLACK.alpha(0.16))
            .center()
            .child(view::label(format!("{percent:.0}%"), 12., 600., t.accent)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use verve_browser::workspace::Workspace;

    #[test]
    fn a_late_drag_can_only_change_the_original_pane_group() {
        let mut workspace = Workspace::default();
        let space = workspace.current_mut();
        assert!(space.split.insert(8, 9, false));
        let resize = Resize {
            space: space.id,
            profile: space.profile,
            drag: PaneDrag::begin(&space.split, 0, 700., 1.25, 350., false).expect("divider"),
        };
        space.split.resize(0, 390., 700.);
        assert!(resize.matches(space));
        space.profile += 1;
        assert!(!resize.matches(space));
        space.profile -= 1;
        assert!(space.split.insert(8, 9, true));
        assert!(!resize.matches(space));
        space.split.remove(9);
        assert!(!resize.matches(space));
    }
}
