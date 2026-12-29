//! The cursor over a page: which one a hitbox asks for, the GPUI cursor that shows it and the name
//! Electron's `cursor-changed` reports it by.
//!
//! The page's `cursor: auto` is left to the shell, as it is left to the browser: over a link it
//! is the hand and over a field a person types in it is the I-beam. The names are what Electron
//! 39.8.10 reports (observed with `webContents.sendInputEvent` over a box of each `cursor`).

#[cfg(feature = "gpui")]
use gpui::CursorStyle;
use verve_dom::{NodeId, Snapshot};
use verve_layout::Cursor;

use crate::link;

/// The cursor a pointer over `node` shows, given the `cursor` its box asks for: a value other
/// than `auto` is taken as it is.
pub fn resolve(snapshot: Option<&Snapshot>, node: NodeId, asked: Cursor) -> Cursor {
    if asked != Cursor::Auto {
        return asked;
    }
    let Some(snapshot) = snapshot else {
        return Cursor::Default;
    };
    if link::href_of(snapshot, node).is_some() {
        Cursor::Pointer
    } else if shows_ibeam(snapshot, node) {
        Cursor::Text
    } else {
        Cursor::Default
    }
}

/// The element a pointer over the text node `node` is over: its parent (the node itself when it
/// is an element, as the text a pseudo-element generates has).
pub(crate) fn element_of(snapshot: &Snapshot, node: NodeId) -> NodeId {
    let dom = &snapshot.dom;
    match dom.get(node) {
        Some(found) if found.tag().is_none() => dom.parent(node).unwrap_or(node),
        _ => node,
    }
}

/// Whether the text of `node` can be selected, which makes the `auto` cursor over it the I-beam:
/// it is not inside a control that draws its own text (a button, a drop-down, a summary) and no
/// `user-select: none` is on it (Electron 39.8.10, `p32g/cur`: the words of a paragraph give
/// `text`, a `user-select: none` block and a button give the arrow). The property is inherited, so
/// the element's own computed value says what is around it, and an inner `user-select: text` wins
/// over an outer `none`: the layout's rule (`user-select`, else the prefixed name, which Chromium
/// aliases).
pub(crate) fn selectable(snapshot: Option<&Snapshot>, node: NodeId) -> bool {
    let Some(snapshot) = snapshot else {
        return false;
    };
    let own = snapshot.style(node, "user-select");
    if own.map(str::trim) == Some("none") {
        return false;
    }
    let dom = &snapshot.dom;
    let mut at = Some(node);
    while let Some(up) = at {
        let tag = dom.get(up).and_then(|found| found.tag());
        if matches!(
            tag,
            Some("button" | "select" | "option" | "summary" | "input")
        ) {
            return false;
        }
        at = dom.parent(up);
    }
    true
}

/// Whether an `<input>` of this `type` takes typed text: the ones that do not are the buttons,
/// the boxes, the pickers and the files. A `type` nobody knows is a text field, as in Chromium.
fn text_kind(kind: &str) -> bool {
    !matches!(
        kind,
        "checkbox"
            | "radio"
            | "button"
            | "submit"
            | "reset"
            | "image"
            | "file"
            | "color"
            | "range"
            | "hidden"
            | "date"
            | "time"
            | "datetime-local"
            | "month"
            | "week"
    )
}

/// What the page's text fields are to the shell: the one place that says which element takes
/// typed text, an input method, an echo or an I-beam, so that no two answers part ways.
#[cfg_attr(not(feature = "gpui"), allow(dead_code))]
#[derive(Clone, Debug)]
pub(crate) struct Field {
    pub node: NodeId,
    kind: Kind,
    readonly: bool,
}

#[derive(Clone, Debug, PartialEq)]
enum Kind {
    /// An `<input>` of this `type`, lower-cased, `""` when it has none.
    Input(String),
    Textarea,
    /// An editing host (`contenteditable`).
    Editable,
}

impl Field {
    /// The text field `node` is: a text `<input>`, a `<textarea>` (read-only or not: observed in
    /// Electron 39.8.10, a read-only input and a `type=foo` one show the I-beam), or an editing
    /// host. `None` for anything else.
    pub(crate) fn of(snapshot: &Snapshot, node: NodeId) -> Option<Self> {
        let dom = &snapshot.dom;
        let kind = match dom.get(node).and_then(|n| n.tag()) {
            Some("textarea") => Kind::Textarea,
            Some("input") => {
                let kind = dom.get_attr(node, "type").unwrap_or_default();
                let kind = kind.to_ascii_lowercase();
                if !text_kind(&kind) {
                    return None;
                }
                Kind::Input(kind)
            }
            _ => dom.editing_host(node).map(|_| Kind::Editable)?,
        };
        let readonly = dom.get(node).is_some_and(|n| n.attr("readonly").is_some());
        Some(Self {
            node,
            kind,
            readonly,
        })
    }

    /// Whether a person can type in it: it is not read-only.
    #[cfg(feature = "gpui")]
    pub(crate) fn takes_text(&self) -> bool {
        !self.readonly
    }

    /// Whether it is a one-line `<input>`.
    #[cfg(feature = "gpui")]
    pub(crate) fn is_input(&self) -> bool {
        matches!(self.kind, Kind::Input(_))
    }

    /// Whether it is a password's: Chromium turns the input method off there (from its source;
    /// hidden windows cannot show it), and what is typed is not shown.
    #[cfg(feature = "gpui")]
    pub(crate) fn password(&self) -> bool {
        matches!(&self.kind, Kind::Input(kind) if kind == "password")
    }

    /// Whether an input method may compose in it.
    #[cfg(feature = "gpui")]
    pub(crate) fn accepts_ime(&self) -> bool {
        self.takes_text() && !self.password()
    }

    /// Whether what is typed in it can be shown before the page has it: an `<input>` that holds
    /// plain text (or a password's bullets).
    #[cfg(feature = "gpui")]
    pub(crate) fn echoable(&self) -> bool {
        matches!(&self.kind, Kind::Input(kind)
            if matches!(kind.as_str(), "" | "text" | "search" | "url" | "tel" | "email" | "password"))
    }
}

/// Whether `node` is a field that shows the I-beam.
fn shows_ibeam(snapshot: &Snapshot, node: NodeId) -> bool {
    Field::of(snapshot, node).is_some()
}

/// The field with the keyboard, if a person can type in it.
#[cfg(feature = "gpui")]
pub(crate) fn focused_field(snapshot: &Snapshot) -> Option<Field> {
    let dom = &snapshot.dom;
    let focused = dom.focused.filter(|id| dom.is_connected(*id))?;
    Field::of(snapshot, focused).filter(Field::takes_text)
}

/// Resolves a text node (or pseudo-element generated text) to its target element and effective
/// cursor, returning `None` when `pointer-events: none` applies.
pub fn text_hit(snapshot: &Snapshot, text: NodeId) -> Option<(NodeId, Cursor)> {
    let element = element_of(snapshot, text);
    if snapshot.style(element, "pointer-events").map(str::trim) == Some("none") {
        return None;
    }
    let asked = snapshot
        .style(element, "cursor")
        .map_or(Cursor::Auto, Cursor::parse);
    let target = snapshot
        .pseudo_source(element)
        .map_or(element, |(source, _)| source);
    let shown = resolve(Some(snapshot), target, asked);
    let over_text =
        asked == Cursor::Auto && shown == Cursor::Default && selectable(Some(snapshot), target);
    Some((target, if over_text { Cursor::Text } else { shown }))
}

/// The GPUI cursor that looks like `cursor`; the ones GPUI has no picture for are the arrow
/// (`none` cannot be hidden through GPUI, P32's 「状态」).
#[cfg(feature = "gpui")]
pub(crate) fn style(cursor: Cursor) -> CursorStyle {
    match cursor {
        Cursor::Pointer => CursorStyle::PointingHand,
        Cursor::Text => CursorStyle::IBeam,
        Cursor::VerticalText => CursorStyle::IBeamCursorForVerticalLayout,
        Cursor::Crosshair => CursorStyle::Crosshair,
        Cursor::Grab => CursorStyle::OpenHand,
        Cursor::Grabbing => CursorStyle::ClosedHand,
        Cursor::NotAllowed | Cursor::NoDrop => CursorStyle::OperationNotAllowed,
        Cursor::Alias => CursorStyle::DragLink,
        Cursor::Copy => CursorStyle::DragCopy,
        Cursor::ContextMenu => CursorStyle::ContextualMenu,
        Cursor::ColResize => CursorStyle::ResizeColumn,
        Cursor::RowResize => CursorStyle::ResizeRow,
        Cursor::EwResize | Cursor::EResize | Cursor::WResize => CursorStyle::ResizeLeftRight,
        Cursor::NsResize | Cursor::NResize | Cursor::SResize => CursorStyle::ResizeUpDown,
        Cursor::NwseResize | Cursor::NwResize | Cursor::SeResize => {
            CursorStyle::ResizeUpLeftDownRight
        }
        Cursor::NeswResize | Cursor::NeResize | Cursor::SwResize => {
            CursorStyle::ResizeUpRightDownLeft
        }
        _ => CursorStyle::Arrow,
    }
}

/// The name `cursor-changed` gives `cursor`. The arrow is called `pointer` and the hand `hand`;
/// `no-drop` is `nodrop` and `all-scroll` is `move`. The side and corner resizes other than
/// `e-resize` and `n-resize` follow their pattern; those two were observed.
#[cfg_attr(not(feature = "gpui"), allow(dead_code))]
pub(crate) fn name(cursor: Cursor) -> &'static str {
    match cursor {
        Cursor::Auto | Cursor::Default => "pointer",
        Cursor::Pointer => "hand",
        Cursor::None => "none",
        Cursor::ContextMenu => "context-menu",
        Cursor::Help => "help",
        Cursor::Progress => "progress",
        Cursor::Wait => "wait",
        Cursor::Cell => "cell",
        Cursor::Crosshair => "crosshair",
        Cursor::Text => "text",
        Cursor::VerticalText => "vertical-text",
        Cursor::Alias => "alias",
        Cursor::Copy => "copy",
        Cursor::Move | Cursor::AllScroll => "move",
        Cursor::NoDrop => "nodrop",
        Cursor::NotAllowed => "not-allowed",
        Cursor::Grab => "grab",
        Cursor::Grabbing => "grabbing",
        Cursor::ColResize => "col-resize",
        Cursor::RowResize => "row-resize",
        Cursor::NResize => "n-resize",
        Cursor::EResize => "e-resize",
        Cursor::SResize => "s-resize",
        Cursor::WResize => "w-resize",
        Cursor::NeResize => "ne-resize",
        Cursor::NwResize => "nw-resize",
        Cursor::SeResize => "se-resize",
        Cursor::SwResize => "sw-resize",
        Cursor::EwResize => "ew-resize",
        Cursor::NsResize => "ns-resize",
        Cursor::NeswResize => "nesw-resize",
        Cursor::NwseResize => "nwse-resize",
        Cursor::ZoomIn => "zoom-in",
        Cursor::ZoomOut => "zoom-out",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_names_are_what_electron_reports() {
        for (cursor, name) in [
            (Cursor::Auto, "pointer"),
            (Cursor::Default, "pointer"),
            (Cursor::Pointer, "hand"),
            (Cursor::Text, "text"),
            (Cursor::NoDrop, "nodrop"),
            (Cursor::AllScroll, "move"),
            (Cursor::NwseResize, "nwse-resize"),
            (Cursor::ContextMenu, "context-menu"),
        ] {
            assert_eq!(super::name(cursor), name);
        }
    }

    #[test]
    fn a_cursor_the_page_names_is_taken_as_it_is() {
        assert_eq!(resolve(None, 1, Cursor::Crosshair), Cursor::Crosshair);
        assert_eq!(resolve(None, 1, Cursor::Auto), Cursor::Default);
    }

    #[cfg(feature = "gpui")]
    #[test]
    fn the_hand_is_the_pointer_and_the_arrow_is_the_default() {
        assert_eq!(style(Cursor::Pointer), CursorStyle::PointingHand);
        assert_eq!(style(Cursor::Default), CursorStyle::Arrow);
        assert_eq!(style(Cursor::Text), CursorStyle::IBeam);
    }
}
