//! JS bindings for the HTML Popover API: `HTMLElement.prototype.{showPopover,hidePopover,togglePopover}`,
//! `beforetoggle` / `toggle` (`ToggleEvent`) dispatch, `popovertarget` activation, and
//! light-dismiss on outside pointer press or Escape.

use boa_engine::{Context, JsResult, JsValue};
use verve::native::{arg, get, js_text};

use crate::bind::node::{read_dom, with_dom, wrap};
use crate::bind::{dom_error, node_of};
use crate::dom::{NodeId, PopoverState};

/// `HTMLElement.prototype.showPopover(options?)`
pub(crate) fn show_popover(
    this: &JsValue,
    args: &[JsValue],
    cx: &mut Context,
) -> JsResult<JsValue> {
    let id = node_of(this)?;
    let source = extract_source(&arg(args, 0), cx)?;
    show_popover_node(cx, id, source)?;
    Ok(JsValue::undefined())
}

/// `HTMLElement.prototype.hidePopover()`
pub(crate) fn hide_popover(this: &JsValue, _: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let id = node_of(this)?;
    hide_popover_node(cx, id, true)?;
    Ok(JsValue::undefined())
}

/// `HTMLElement.prototype.togglePopover(optionsOrForce?)`
pub(crate) fn toggle_popover(
    this: &JsValue,
    args: &[JsValue],
    cx: &mut Context,
) -> JsResult<JsValue> {
    let id = node_of(this)?;
    let first = arg(args, 0);
    let (force, source) = if first.is_undefined() {
        (None, None)
    } else if first.is_boolean() {
        (Some(first.to_boolean()), None)
    } else if first.is_object() {
        let f = get(&first, "force", cx)?;
        let force = (!f.is_undefined()).then(|| f.to_boolean());
        let source = extract_source(&first, cx)?;
        (force, source)
    } else {
        (Some(first.to_boolean()), None)
    };

    let (state, is_open) = read_dom(cx, |dom| (dom.popover_state(id), dom.is_popover_open(id)));
    if state.is_none() {
        return Err(dom_error(
            cx,
            "Not supported on elements that are not popovers.",
            "NotSupportedError",
        ));
    }
    let want_show = match force {
        Some(true) => !is_open,
        Some(false) => false,
        None => !is_open,
    };
    let want_hide = match force {
        Some(false) => is_open,
        Some(true) => false,
        None => is_open,
    };
    if want_show {
        show_popover_node(cx, id, source)?;
    } else if want_hide {
        hide_popover_node(cx, id, true)?;
    } else {
        // Still validate disconnected / modal conflict when force matches current state.
        validate_popover_for_action(cx, id, !is_open)?;
    }
    Ok(read_dom(cx, |dom| dom.is_popover_open(id)).into())
}

/// Extracts optional `options.source` element from a `ShowPopoverOptions` / `TogglePopoverOptions`.
fn extract_source(options: &JsValue, cx: &mut Context) -> JsResult<Option<NodeId>> {
    if !options.is_object() {
        return Ok(None);
    }
    let val = get(options, "source", cx)?;
    if val.is_undefined() || val.is_null() {
        return Ok(None);
    }
    node_of(&val).map(Some)
}

fn validate_popover_for_action(cx: &mut Context, id: NodeId, for_show: bool) -> JsResult<()> {
    let check = read_dom(cx, |dom| {
        if dom.popover_state(id).is_none() {
            return Err((
                "Not supported on elements that are not popovers.",
                "NotSupportedError",
            ));
        }
        if for_show {
            if !dom.is_connected(id) {
                return Err((
                    "Cannot show a popover that is not connected to a document.",
                    "InvalidStateError",
                ));
            }
            if dom.is_fullscreen(id) || dom.is_modal(id) {
                return Err((
                    "Cannot show a popover that is already fullscreen or open as a modal dialog.",
                    "InvalidStateError",
                ));
            }
        }
        Ok(())
    });
    if let Err((msg, name)) = check {
        return Err(dom_error(cx, msg, name));
    }
    Ok(())
}

/// Shows popover `id`, firing cancelable `beforetoggle`, closing non-ancestor `auto` popovers,
/// pushing to the top layer, and firing `toggle`.
pub(crate) fn show_popover_node(
    cx: &mut Context,
    id: NodeId,
    source: Option<NodeId>,
) -> JsResult<()> {
    validate_popover_for_action(cx, id, true)?;
    if read_dom(cx, |dom| dom.is_popover_open(id)) {
        return Ok(());
    }
    let allowed = dispatch_toggle_event(cx, id, "beforetoggle", "closed", "open", true, source)?;
    if !allowed {
        return Ok(());
    }
    // Re-check validity in case a `beforetoggle` listener mutated attributes or disconnected `id`.
    let state = read_dom(cx, |dom| {
        if !dom.is_connected(id)
            || dom.is_popover_open(id)
            || dom.is_fullscreen(id)
            || dom.is_modal(id)
        {
            None
        } else {
            dom.popover_state(id)
        }
    });
    let Some(state) = state else {
        return Ok(());
    };

    // Hide conflicting open popovers based on popover state & nesting ancestry.
    match state {
        PopoverState::Auto => {
            let ancestor = read_dom(cx, |dom| dom.topmost_popover_ancestor(id, source, false));
            hide_auto_popovers_above(cx, ancestor)?;
        }
        PopoverState::Hint => {
            let ancestor = read_dom(cx, |dom| dom.topmost_popover_ancestor(id, source, false));
            let to_hide = read_dom(cx, |dom| dom.hint_popovers_above(ancestor));
            for other in to_hide {
                hide_single_popover(cx, other)?;
            }
        }
        PopoverState::Manual => {}
    }

    // Re-verify `id` is still eligible after hiding other popovers' event handlers ran.
    let still_ok = read_dom(cx, |dom| {
        dom.is_connected(id)
            && dom.popover_state(id).is_some()
            && !dom.is_popover_open(id)
            && !dom.is_fullscreen(id)
            && !dom.is_modal(id)
    });
    if !still_ok {
        return Ok(());
    }
    with_dom(cx, |dom| dom.open_popover_state(id, source));
    let _ = dispatch_toggle_event(cx, id, "toggle", "closed", "open", false, source)?;
    Ok(())
}

/// Hides popover `id` (and any nested `auto` popovers stacked above it).
pub(crate) fn hide_popover_node(
    cx: &mut Context,
    id: NodeId,
    throw_if_not_popover: bool,
) -> JsResult<()> {
    let (state, is_open) = read_dom(cx, |dom| (dom.popover_state(id), dom.is_popover_open(id)));
    if state.is_none() {
        if throw_if_not_popover {
            return Err(dom_error(
                cx,
                "Not supported on elements that are not popovers.",
                "NotSupportedError",
            ));
        }
        return Ok(());
    }
    if !is_open {
        return Ok(());
    }
    if matches!(state, Some(PopoverState::Auto)) {
        hide_auto_popovers_above(cx, Some(id))?;
    }
    hide_single_popover(cx, id)
}

/// Hides all open `auto` / `hint` popovers strictly above `ancestor` in top-to-bottom order.
pub(crate) fn hide_auto_popovers_above(cx: &mut Context, ancestor: Option<NodeId>) -> JsResult<()> {
    // Re-query each iteration in case a listener closed additional popovers.
    for _ in 0..256 {
        let next = read_dom(cx, |dom| {
            dom.auto_popovers_above(ancestor).into_iter().next()
        });
        let Some(top) = next else {
            break;
        };
        hide_single_popover(cx, top)?;
    }
    Ok(())
}

/// Hides one open popover, firing non-cancelable `beforetoggle` and `toggle`.
fn hide_single_popover(cx: &mut Context, id: NodeId) -> JsResult<()> {
    if !read_dom(cx, |dom| dom.is_popover_open(id)) {
        return Ok(());
    }
    let _ = dispatch_toggle_event(cx, id, "beforetoggle", "open", "closed", false, None)?;
    let closed = with_dom(cx, |dom| dom.close_popover_state(id));
    if closed {
        let _ = dispatch_toggle_event(cx, id, "toggle", "open", "closed", false, None)?;
    }
    Ok(())
}

/// Light-dismiss on outside pointer press: hides open `auto` popovers not containing `target`.
pub(crate) fn light_dismiss_pointer(cx: &mut Context, target: NodeId) {
    let has_auto = read_dom(cx, |dom| dom.topmost_auto_popover().is_some());
    if !has_auto {
        return;
    }
    let ancestor = read_dom(cx, |dom| dom.topmost_popover_ancestor(target, None, true));
    if let Err(err) = hide_auto_popovers_above(cx, ancestor) {
        verve::report(cx, &err);
    }
}

/// Light-dismiss on Escape key: hides the topmost open `auto` / `hint` popover.
/// Returns `true` if a popover was dismissed.
pub(crate) fn light_dismiss_escape(cx: &mut Context) -> bool {
    let top = read_dom(cx, |dom| dom.topmost_auto_popover());
    let Some(id) = top else {
        return false;
    };
    if let Err(err) = hide_popover_node(cx, id, false) {
        verve::report(cx, &err);
    }
    true
}

/// Handles `popovertarget` / `popovertargetaction` activation on a clicked `<button>` / `<input>`.
pub(crate) fn activate_popover_target(cx: &mut Context, invoker: NodeId) -> JsResult<bool> {
    let action_and_target = read_dom(cx, |dom| {
        let node = dom.get(invoker)?;
        let tag = node.tag()?;
        if tag != "button" && tag != "input" {
            return None;
        }
        let target_id = node.attr("popovertarget")?;
        if target_id.is_empty() {
            return None;
        }
        let root = dom.root_of(invoker);
        let target = dom.element_by_id(root, target_id)?;
        dom.popover_state(target)?;
        let action = node
            .attr("popovertargetaction")
            .unwrap_or("toggle")
            .to_ascii_lowercase();
        Some((target, action))
    });
    let Some((target, action)) = action_and_target else {
        return Ok(false);
    };
    match action.as_str() {
        "show" => show_popover_node(cx, target, Some(invoker))?,
        "hide" => hide_popover_node(cx, target, false)?,
        _ => {
            if read_dom(cx, |dom| dom.is_popover_open(target)) {
                hide_popover_node(cx, target, false)?;
            } else {
                show_popover_node(cx, target, Some(invoker))?;
            }
        }
    }
    Ok(true)
}

fn dispatch_toggle_event(
    cx: &mut Context,
    id: NodeId,
    kind: &str,
    old_state: &str,
    new_state: &str,
    cancelable: bool,
    source: Option<NodeId>,
) -> JsResult<bool> {
    let source_val = source.map_or_else(JsValue::null, |s| wrap(cx, s));
    let init = [
        ("bubbles", false.into()),
        ("cancelable", cancelable.into()),
        ("composed", false.into()),
        ("oldState", js_text(old_state)),
        ("newState", js_text(new_state)),
        ("source", source_val),
    ];
    crate::bind::events::fire_at(cx, id, "ToggleEvent", kind, &init, true)
}
