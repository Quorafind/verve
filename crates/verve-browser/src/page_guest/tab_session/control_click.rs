//! 控制台只能向当前页面中仍然有效的目标派发一次原生左键点击。

use std::time::Instant;

use verve_dom::{NodeId, Pointer};
use verve_page::{PageInput, PointerKind};

use super::{Job, Reply, TabSession, WebPageGuest};
use crate::geometry::disabled;

impl TabSession {
    /// 按下和释放放进同一任务，避免两次输入之间被切页或新的页面任务打断。
    pub(crate) fn send_control_click(
        &self,
        target: NodeId,
        hitbox: NodeId,
        point: [f32; 2],
        deadline: Instant,
        complete: impl FnOnce(bool) + Send + 'static,
    ) {
        if let Some(renderer) = &self.renderer {
            renderer.request(
                Job::ControlClick {
                    target,
                    hitbox,
                    point,
                    deadline,
                },
                move |reply| complete(matches!(reply, Reply::Click(true))),
            );
        }
    }
}

impl WebPageGuest {
    pub(in crate::page_guest) fn control_click(
        &mut self,
        target: NodeId,
        hitbox: NodeId,
        [x, y]: [f32; 2],
        deadline: Instant,
    ) -> bool {
        if self.lifecycle.frozen || self.document.is_hidden() {
            return false;
        }
        self.flush_viewport();
        self.flush_pointer_move();
        // 行内文本可能共用段落的命中框。复核框和文字所属元素，防止过期目标
        // 走普通鼠标事件的坐标回退路径，误点下面的新元素。
        if self.document.hit_test(x, y) != Some(hitbox) {
            return false;
        }
        {
            let dom = self.document.dom();
            if !dom.is_shown(target) || disabled(&dom, target) || disabled(&dom, hitbox) {
                return false;
            }
        }
        // 刷新悬停状态可能执行页面脚本。按下之前再检查，按下后仍须成对释放。
        if Instant::now() >= deadline {
            return false;
        }
        for (kind, buttons) in [(PointerKind::Down, 1), (PointerKind::Up, 0)] {
            self.apply_input(PageInput::Pointer {
                kind,
                pointer: Pointer {
                    x,
                    y,
                    buttons,
                    count: 1,
                    ..Pointer::default()
                },
                target: Some(target),
            });
        }
        true
    }
}
