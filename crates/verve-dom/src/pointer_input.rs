//! The pointer, the wheel and the focus: what a person's mouse does to the document, as the DOM's
//! events with the default actions a browser has for them.

use boa_engine::JsValue;

use crate::dom::NodeId;
use crate::person::Act;
use crate::state::State;
use crate::{Document, Pointer, bind, person};

impl Document {
    /// The element under `(x, y)`, from what was last painted: what the pointer's events
    /// target. `None` outside every painted box.
    pub fn hit_test(&self, x: f32, y: f32) -> Option<NodeId> {
        hit_test(&self.laid(), x, y).first().copied()
    }

    pub(crate) fn pointer_target(&self, pointer: &Pointer) -> NodeId {
        let hit = {
            let state = self.laid();
            hit_test(&state, pointer.x, pointer.y)
                .first()
                .copied()
                .unwrap_or(state.dom.body)
        };
        self.event_target(hit, pointer)
    }

    /// What a pointer event at `pointer` is for when it landed on `node`, whoever found `node`
    /// (the hit test here, or a drawer's hitboxes): the row's `<option>` over a list box, the node
    /// itself anywhere else. A drawer's hitbox over a list box is the `<select>`.
    pub(crate) fn event_target(&self, node: NodeId, pointer: &Pointer) -> NodeId {
        self.option_under(node, pointer.y).unwrap_or(node)
    }

    /// The fields of a mouse event for `pointer` translated into `target`'s document viewport.
    fn pointer_init_for(
        &self,
        target: NodeId,
        pointer: &Pointer,
        buttons: u16,
    ) -> Vec<(&'static str, JsValue)> {
        person::fields_for(
            &self.state.borrow(),
            target,
            pointer,
            buttons,
            pointer.count.max(1),
        )
    }

    pub(crate) fn fire(
        &self,
        runtime: &mut verve::Runtime,
        node: NodeId,
        class: &str,
        kind: &str,
        init: &[(&str, JsValue)],
    ) -> bool {
        let context = runtime.context();
        match bind::events::fire_at(context, node, class, kind, init, true) {
            Ok(allowed) => allowed,
            Err(error) => {
                verve::report(context, &error);
                true
            }
        }
    }

    /// The pointer moved to `pointer`'s place: see [`Document::pointer_move_on`].
    pub fn pointer_move(&self, runtime: &mut verve::Runtime, pointer: &Pointer) {
        let target = self.pointer_target(pointer);
        self.pointer_move_on(runtime, target, pointer);
    }

    /// The pointer left the document.
    pub fn pointer_leave(&self, runtime: &mut verve::Runtime) {
        self.hover_node(runtime, None, &Pointer::default());
        runtime.run_microtasks();
    }

    /// The pointer is over `node` now (or over nothing): the hover events and `:hover`, without
    /// hit testing — for a drawer that knows which node is under the pointer itself.
    pub fn hover(&self, runtime: &mut verve::Runtime, node: Option<NodeId>, pointer: &Pointer) {
        self.hover_node(runtime, node, pointer);
        runtime.run_microtasks();
    }

    /// A button pressed at `pointer`: `pointerdown` and `mousedown` at the element under it,
    /// `:active`, and — unless `mousedown` was prevented — the focus moving to it (or to what
    /// focusable thing it is in; away, for none). Answers whether nothing prevented it.
    pub fn pointer_down(&self, runtime: &mut verve::Runtime, pointer: &Pointer) -> bool {
        let target = self.pointer_target(pointer);
        self.press_down(runtime, target, pointer, true)
    }

    /// [`Document::pointer_down`] on `node`, without hit testing.
    pub fn pointer_down_on(
        &self,
        runtime: &mut verve::Runtime,
        node: NodeId,
        pointer: &Pointer,
    ) -> bool {
        self.press_down(runtime, self.event_target(node, pointer), pointer, true)
    }

    fn press_down(
        &self,
        runtime: &mut verve::Runtime,
        target: NodeId,
        pointer: &Pointer,
        placed: bool,
    ) -> bool {
        self.person(Act::Press);
        self.hover_node(runtime, Some(target), pointer);
        let held = match pointer.button {
            1 => 4,
            2 => 2,
            3 => 8,
            4 => 16,
            _ => 1,
        };
        let held = held | pointer.buttons;
        let init = person::fields_for(&self.state.borrow(), target, pointer, held, 0);
        let pointer_allowed = self.fire(runtime, target, "PointerEvent", "pointerdown", &init);
        // HTML §6.12.4: light-dismiss `auto` popovers on pointer press outside them.
        bind::element::light_dismiss_pointer(runtime.context(), target);
        let init = self.pointer_init_for(target, pointer, held);
        let allowed =
            pointer_allowed && self.fire(runtime, target, "MouseEvent", "mousedown", &init);
        {
            let mut state = self.state.borrow_mut();
            state.set_active(Some(target));
        }
        self.view.borrow_mut().pressed = Some(target);
        if allowed && pointer.button <= 2 {
            let context = runtime.context();
            let focus = {
                let target_doc = self.state.borrow().dom.node_document(target);
                let mut at = Some(target);
                let mut found = None;
                while let Some(node) = at {
                    if bind::node::read_dom(context, |dom| bind::events::is_focusable(dom, node)) {
                        found = Some(node);
                        break;
                    }
                    let delegating_host =
                        self.state.borrow().dom.shadow_root(node).is_some_and(|r| {
                            self.state
                                .borrow()
                                .dom
                                .shadow(r)
                                .is_some_and(|s| s.delegates_focus)
                        });
                    if delegating_host {
                        let delegated = bind::node::read_dom(context, |dom| {
                            dom.focus_target(node, bind::events::is_focusable)
                        });
                        if delegated != node {
                            found = Some(delegated);
                            break;
                        }
                    }
                    at = self
                        .state
                        .borrow()
                        .dom
                        .focus_flat_parent(node)
                        .filter(|p| self.state.borrow().dom.node_document(*p) == target_doc);
                }
                found
            };
            if focus.is_none() {
                self.pointer_missed();
            }
            if let Err(error) = bind::events::set_focus_from(context, focus, true) {
                verve::report(context, &error);
            }
            if let Some(focus) = focus {
                let field = self
                    .state
                    .borrow()
                    .dom
                    .get(focus)
                    .is_some_and(|n| n.draft().is_some());
                if field {
                    bind::node::with_dom(runtime.context(), |dom| {
                        bind::element::ensure_draft(dom, focus)
                    });
                }
            }
        }
        // After the focus has moved: Chromium focuses before it selects.
        if allowed {
            self.drag_pressed(runtime, target, (pointer, placed));
            // The pop-up of a drop-down opens on a press `mousedown` did not prevent.
            if let Some(select) = self.dropdown_under(target).filter(|_| pointer.button == 0) {
                self.open_select(select);
            }
        }
        runtime.run_microtasks();
        allowed
    }

    /// The button let go at `pointer`: `pointerup` and `mouseup`, then what the button makes of
    /// it where it went down and came up — `click` (with its activation: a box ticked, a form
    /// submitted, a label's control pressed) and `dblclick` on the second of two for the
    /// primary button, `auxclick` for the middle, `contextmenu` for the secondary. Answers
    /// whether nothing prevented the click.
    pub fn pointer_up(&self, runtime: &mut verve::Runtime, pointer: &Pointer) -> bool {
        let target = self.pointer_target(pointer);
        self.release(runtime, target, pointer).is_some()
    }

    /// [`Document::pointer_up`] on `node`, without hit testing.
    pub fn pointer_up_on(
        &self,
        runtime: &mut verve::Runtime,
        node: NodeId,
        pointer: &Pointer,
    ) -> bool {
        self.release(runtime, self.event_target(node, pointer), pointer)
            .is_some()
    }

    /// 释放右键，返回实际收到且未取消 `contextmenu` 的节点。
    /// 视图过期时重新命中一次，事件处理后不再按坐标猜测目标。
    pub fn secondary_up(
        &self,
        runtime: &mut verve::Runtime,
        target: Option<NodeId>,
        pointer: &Pointer,
    ) -> Option<NodeId> {
        if pointer.button != 2 {
            return None;
        }
        let target = match target.filter(|node| self.dom().is_connected(*node)) {
            Some(node) => self.event_target(node, pointer),
            None => self.pointer_target(pointer),
        };
        self.release(runtime, target, pointer)
    }

    /// 向指定元素单独派发可取消的菜单事件，键盘唤起时无需模拟按键或鼠标点击。
    pub fn context_menu_on(
        &self,
        runtime: &mut verve::Runtime,
        target: NodeId,
        pointer: &Pointer,
    ) -> bool {
        let connected = self.dom().is_connected(target);
        let allowed = connected && {
            let init =
                person::fields_for(&self.state.borrow(), target, pointer, pointer.buttons, 0);
            self.fire(runtime, target, "PointerEvent", "contextmenu", &init)
        };
        runtime.run_microtasks();
        allowed && self.dom().is_connected(target)
    }

    fn release(
        &self,
        runtime: &mut verve::Runtime,
        target: NodeId,
        pointer: &Pointer,
    ) -> Option<NodeId> {
        self.person(Act::Release);
        if let Some(dropped) = self.drag_released(runtime, target, pointer) {
            return dropped.then_some(target);
        }
        let none = person::fields_for(&self.state.borrow(), target, pointer, pointer.buttons, 0);
        self.fire(runtime, target, "PointerEvent", "pointerup", &none);
        let init = self.pointer_init_for(target, pointer, pointer.buttons);
        self.fire(runtime, target, "MouseEvent", "mouseup", &init);
        {
            let mut state = self.state.borrow_mut();
            state.set_active(None);
        }
        self.range_changed(runtime);
        let pending_media_button = self.view.borrow_mut().drag.media_button.take();
        let pressed = self.view.borrow_mut().pressed.take();
        // The click goes to what both the press and the release were in within the same document.
        let clicked = match pressed {
            Some(down) => {
                let dom = &self.state.borrow().dom;
                let target_doc = dom.node_document(target);
                if dom.node_document(down) != target_doc {
                    None
                } else {
                    let mut at = Some(target);
                    let mut found = None;
                    while let Some(node) = at {
                        if dom.shadow_including_contains(node, down) {
                            found = Some(node);
                            break;
                        }
                        at = dom
                            .flat_parent(node)
                            .filter(|p| dom.node_document(*p) == target_doc);
                    }
                    found
                }
            }
            None => Some(target),
        };
        // 视图用 document 表示按下后移到页面之外。清理按压状态，但不打开任何菜单。
        let mut allowed = pointer.button != 2;
        if let Some(clicked) = clicked {
            match pointer.button {
                0 => {
                    let context = runtime.context();
                    allowed = bind::events::click(context, clicked, &init, Some(pointer.modifiers))
                        .unwrap_or_else(|error| {
                            verve::report(context, &error);
                            true
                        });
                    if allowed && let Some(btn) = pending_media_button {
                        self.media_clicked(runtime, clicked, btn, pointer);
                    }
                    if pointer.count == 2 {
                        self.fire(runtime, clicked, "MouseEvent", "dblclick", &init);
                    }
                }
                2 if clicked == self.document_node() => {}
                2 => {
                    // Chromium says `auxclick` for the secondary button too, ahead of the menu.
                    self.fire(runtime, clicked, "PointerEvent", "auxclick", &init);
                    return self
                        .context_menu_on(runtime, clicked, pointer)
                        .then_some(clicked);
                }
                _ => {
                    allowed = self.fire(runtime, clicked, "PointerEvent", "auxclick", &init);
                }
            }
        }
        runtime.run_microtasks();
        allowed.then_some(clicked.unwrap_or(target))
    }

    /// A press on `node` from start to end — down, up, click — as a pointer at its painted
    /// box's middle: for a drawer that hit tests itself, and for tests.
    pub fn press(&self, runtime: &mut verve::Runtime, node: NodeId) -> bool {
        let rect = self.rect(node).unwrap_or_default();
        let pointer = Pointer {
            x: rect.x + rect.width / 2.,
            y: rect.y + rect.height / 2.,
            count: 1,
            ..Pointer::default()
        };
        self.press_down(runtime, node, &pointer, false);
        self.release(runtime, node, &pointer).is_some()
    }

    /// The wheel turned at `pointer`: `wheel` at the element under it. Answers whether nothing
    /// prevented it — whether the drawer should scroll.
    pub fn wheel(
        &self,
        runtime: &mut verve::Runtime,
        pointer: &Pointer,
        delta_x: f32,
        delta_y: f32,
    ) -> bool {
        let target = self.pointer_target(pointer);
        self.wheel_on(runtime, target, pointer, (delta_x, delta_y))
    }

    /// The element with the keyboard.
    pub fn focused(&self) -> Option<NodeId> {
        self.state.borrow().dom.focused
    }

    /// Gives `node` the focus (or takes it away), with the focus events.
    pub fn focus(&self, runtime: &mut verve::Runtime, node: Option<NodeId>) {
        let context = runtime.context();
        if let Err(error) = bind::events::set_focus_from(context, node, true) {
            verve::report(context, &error);
        }
        runtime.run_microtasks();
    }
}

/// The nodes under the point `(x, y)`, innermost first: the deepest painted box that holds the
/// point, then each element it is in — what `elementFromPoint` answers and what the pointer
/// events of [`Document::pointer_move`] target.
pub(crate) fn hit_test(state: &State, x: f32, y: f32) -> Vec<NodeId> {
    let dom = &state.dom;
    // The drawer's own hit test knows the generated boxes, `pointer-events` and the paint order.
    let drawn = state
        .hit_hook
        .as_ref()
        .and_then(|hook| hook(x, y))
        .filter(|node| {
            dom.is_connected(*node)
                && dom.is_shown(*node)
                && dom.get(*node).is_some_and(|n| n.is_element())
        });
    // Else the deepest painted box holding the point; of two as deep, the later in document order.
    let mut best: Option<(usize, NodeId)> = drawn.map(|node| (0, node));
    for (node, rect) in state.rects.iter().filter(|_| drawn.is_none()) {
        if !rect.contains(x, y)
            || !dom.is_connected(*node)
            || !dom.get(*node).is_some_and(|n| n.is_element())
        {
            continue;
        }
        if !dom.is_shown(*node) {
            continue;
        }
        let depth = std::iter::successors(Some(*node), |n| dom.flat_parent(*n)).count();
        let better = match best {
            None => true,
            Some((d, other)) => depth > d || (depth == d && dom.order(*node, other).is_gt()),
        };
        if better {
            best = Some((depth, *node));
        }
    }
    let Some((_, target)) = best else {
        return Vec::new();
    };
    let mut path = vec![target];
    let mut at = dom.flat_parent(target);
    while let Some(parent) = at {
        if dom.get(parent).is_some_and(|n| n.is_element()) {
            path.push(parent);
        }
        at = dom.flat_parent(parent);
    }
    path
}
