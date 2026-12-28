//! What a person did to a page, the view a shell reads back, and shared input dispatch.

use verve::Runtime;
use verve_dom::{Document, NodeId, Pointer};

/// What a person did to the viewport, as the page under it is told.
#[derive(Clone, Debug)]
#[cfg_attr(
    feature = "renderer-process",
    derive(serde::Serialize, serde::Deserialize)
)]
pub enum PageInput {
    /// The page's viewport, in CSS pixels, and the window's scale factor.
    Viewport {
        width: f32,
        height: f32,
        scale: f32,
    },
    ColorScheme {
        dark: bool,
    },
    ScrollOffsets(Vec<(verve_dom::NodeId, [f32; 2])>),
    Frame {
        now: f64,
    },
    Pointer {
        kind: PointerKind,
        pointer: verve_dom::Pointer,
        target: Option<verve_dom::NodeId>,
    },
    /// The wheel turned `dx`, `dy` (as the page's `wheel` event has them). With `smooth` (a mouse
    /// wheel's notch, not a touchpad's pixels) the scroll it causes eases in along
    /// [`verve_layout::Smooth`], a frame at a time, from the instant the shell saw the notch.
    /// Otherwise the page scrolls immediately.
    Wheel {
        pointer: verve_dom::Pointer,
        dx: f32,
        dy: f32,
        target: Option<verve_dom::NodeId>,
        #[cfg_attr(feature = "renderer-process", serde(with = "wheel_age"))]
        smooth: Option<web_time::Instant>,
    },
    Key {
        down: bool,
        key: verve_dom::Key,
    },
    /// An input method's commit, or a paste.
    Text(String),
    /// An input method is composing, or has finished.
    Composition(CompositionEvent),
    /// The window gained (`true`) or lost focus.
    Focus(bool),
    /// The page is drawn to a screen (`true`) or not: the window/tab was hidden or minimized.
    Visibility(bool),
    /// What the clipboard held, in answer to an async clipboard read `call`.
    ClipboardContents {
        call: u64,
        data: verve_dom::ClipboardData,
    },
    /// Files, text or markup dragged in from the system.
    Drag(DragInput),
    /// An option of a `<select>` was picked in the shell's popup: `index` is its place among the
    /// visible options the display list gives for the select.
    Choose {
        select: verve_dom::NodeId,
        index: usize,
    },
    /// The answer to a file input's dialog (`Request::ChooseFiles`).
    Files {
        node: verve_dom::NodeId,
        #[cfg_attr(
            all(feature = "renderer-process", any(unix, windows)),
            serde(with = "verve_dom::native_paths")
        )]
        paths: Vec<std::path::PathBuf>,
    },
    /// A value was chosen in the pop-up of a colour, date or time input.
    Pick {
        node: verve_dom::NodeId,
        value: String,
    },
}

// Instant 只在本进程有意义。发送时记录滚轮事件已经过的时长，
// 接收时用渲染进程自己的单调时钟还原。None 仍代表立即滚动。
#[cfg(feature = "renderer-process")]
mod wheel_age {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use web_time::{Duration, Instant};

    pub fn serialize<S: Serializer>(
        stamp: &Option<Instant>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        stamp.as_ref().map(Instant::elapsed).serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(input: D) -> Result<Option<Instant>, D::Error> {
        Option::<Duration>::deserialize(input)?
            .map(|age| {
                Instant::now()
                    .checked_sub(age)
                    .ok_or_else(|| serde::de::Error::custom("wheel timestamp out of range"))
            })
            .transpose()
    }
}

/// A drag from outside the window, as the shell sees it.
#[derive(Clone, Debug)]
#[cfg_attr(
    feature = "renderer-process",
    derive(serde::Serialize, serde::Deserialize)
)]
pub enum DragInput {
    /// It came into the window at `pointer`, carrying `data`.
    Enter {
        data: verve_dom::ExternalDrag,
        pointer: verve_dom::Pointer,
    },
    /// It moved to `pointer`.
    Over { pointer: verve_dom::Pointer },
    /// It left the window.
    Leave,
    /// It was let go at `pointer`.
    Drop { pointer: verve_dom::Pointer },
}

/// What an input method is doing with the field or editable region that has the keyboard.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(
    feature = "renderer-process",
    derive(serde::Serialize, serde::Deserialize)
)]
pub enum CompositionEvent {
    /// It is composing `text` at the caret, replacing what it composed before; `selection` is
    /// where its caret sits inside `text`, in UTF-16 units.
    Update {
        text: String,
        selection: Option<std::ops::Range<usize>>,
    },
    /// The composition is over, settled as this text (which may differ from the last update).
    Commit(String),
    /// The composition was abandoned (Escape, focus lost): what it composed goes.
    Cancel,
}

/// What a pointer did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(
    feature = "renderer-process",
    derive(serde::Serialize, serde::Deserialize)
)]
pub enum PointerKind {
    Down,
    Up,
    Move,
    /// The pointer left the page: nothing is under it any more.
    Leave,
}

/// What a webview reports to its host when the pointer moves across the page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HoverNotice {
    /// CSS cursor name under the pointer (e.g. `"pointer"`, `"text"`, `"default"`).
    CursorChanged(String),
    /// Resolved `href` of the hovered link, or empty string when leaving a link.
    UpdateTargetUrl(String),
}

/// What the shell reads of a page to draw it.
pub struct PageView {
    /// The number of the last job the page ran, for whoever waits on one.
    pub applied: u64,
    /// The document as it is now, with what changed since the last view; `None` when nothing did.
    pub update: Option<verve_dom::Update>,
    /// Whether the page asked for an animation frame: send [`PageInput::Frame`].
    pub wants_frame: bool,
    /// The containers a mouse wheel is still easing in the page.
    pub gliding: Vec<verve_dom::NodeId>,
    /// Where a candidate window goes: the caret's box.
    pub ime_rect: Option<verve_dom::Rect>,
    /// What a drop from the system would do where the last [`PageInput::Drag`] left it.
    pub drop_effect: Option<verve_dom::DropEffect>,
    /// The page laid out: what the shell draws. `None` for a page with no layout.
    pub display_list: Option<std::sync::Arc<verve_layout::DisplayList>>,
    /// The pictures the page has decoded, which the display list names by key.
    pub images: std::sync::Arc<verve_layout::ImageTable>,
    /// Latest decoded video frames indexed by DOM `NodeId` (updated independently of
    /// `display_list` so video playback never clones or bumps `DisplayList::revision`).
    pub videos: std::sync::Arc<crate::media::VideoFrameTable>,
    /// The drop-down `<select>` whose pop-up a person asked for with this view's input.
    pub open_select: Option<verve_dom::NodeId>,
}

/// Side effect returned by [`dispatch_person_input`] that the host may want to act on.
#[derive(Clone, Debug)]
pub enum PersonOutcome {
    /// A `keydown` was not prevented by the page (accelerators / browser shortcuts may take it).
    KeyUnhandled(verve_dom::Key),
    /// A secondary button or menu key requested a menu and the page allowed it.
    ContextMenu {
        pointer: Pointer,
        target: Option<NodeId>,
    },
}

/// Returns `target` only when it is still connected in `document`: a node detached by a
/// re-render must not take a click, so the document's own hit test answers instead.
pub fn live_node(document: &Document, target: Option<NodeId>) -> Option<NodeId> {
    let dom = document.dom();
    target.filter(|node| dom.is_connected(*node))
}

/// Dispatches pointer, keyboard, text, IME, and form-control inputs onto `document`.
pub fn dispatch_person_input(
    runtime: &mut Runtime,
    document: &Document,
    input: PageInput,
) -> Option<PersonOutcome> {
    match input {
        PageInput::Pointer {
            kind,
            pointer,
            target,
        } => return pointer_input(runtime, document, kind, &pointer, target),
        PageInput::Key { down: true, key } => {
            let unhandled = document.key_down_unhandled(runtime, &key);
            let m = key.modifiers;
            if unhandled
                && !m.ctrl
                && !m.alt
                && !m.meta
                && (key.key == "ContextMenu" || (key.key == "F10" && m.shift))
            {
                if key.repeat {
                    return None;
                }
                let focus = document.focused();
                let target = focus.unwrap_or_else(|| document.body());
                let rect = document
                    .caret_rect()
                    .or_else(|| focus.and_then(|id| document.rect(id)))
                    .unwrap_or_default();
                let pointer = Pointer {
                    x: rect.x,
                    y: rect.y + rect.height,
                    modifiers: m,
                    ..Pointer::default()
                };
                return document
                    .context_menu_on(runtime, target, &pointer)
                    .then_some(PersonOutcome::ContextMenu {
                        pointer,
                        target: Some(target),
                    });
            }
            return unhandled.then_some(PersonOutcome::KeyUnhandled(key));
        }
        PageInput::Key { down: false, key } => {
            document.key_up(runtime, &key);
        }
        PageInput::Text(text) => document.type_text(runtime, &text),
        PageInput::Composition(event) => match event {
            CompositionEvent::Update { text, selection } => {
                document.compose(runtime, &text, selection)
            }
            CompositionEvent::Commit(text) => document.commit_composition(runtime, &text),
            CompositionEvent::Cancel => document.cancel_composition(runtime),
        },
        PageInput::Choose { select, index } => {
            if let Some(select) = live_node(document, Some(select)) {
                document.choose_option(runtime, select, index);
            }
        }
        PageInput::Files { node, paths } => {
            if let Some(node) = live_node(document, Some(node)) {
                document.choose_files(runtime, node, paths);
            }
        }
        PageInput::Pick { node, value } => {
            if let Some(node) = live_node(document, Some(node)) {
                document.pick_value(runtime, node, &value);
            }
        }
        _ => {}
    }
    None
}

fn pointer_input(
    runtime: &mut Runtime,
    document: &Document,
    kind: PointerKind,
    pointer: &Pointer,
    target: Option<NodeId>,
) -> Option<PersonOutcome> {
    match kind {
        PointerKind::Down => {
            match live_node(document, target) {
                Some(node) => document.pointer_down_on(runtime, node, pointer),
                None => document.pointer_down(runtime, pointer),
            };
        }
        PointerKind::Up if pointer.button == 2 => {
            let target = document.secondary_up(runtime, target, pointer)?;
            return Some(PersonOutcome::ContextMenu {
                pointer: *pointer,
                target: Some(target),
            });
        }
        PointerKind::Up => {
            match live_node(document, target) {
                Some(node) => document.pointer_up_on(runtime, node, pointer),
                None => document.pointer_up(runtime, pointer),
            };
        }
        PointerKind::Move => match live_node(document, target) {
            Some(node) => document.pointer_move_on(runtime, node, pointer),
            None => document.pointer_move(runtime, pointer),
        },
        PointerKind::Leave => document.pointer_leave(runtime),
    }
    None
}

#[cfg(all(test, feature = "renderer-process"))]
mod wire_tests {
    use super::*;
    use web_time::{Duration, Instant};

    fn round_trip(input: PageInput) -> PageInput {
        let bytes = postcard::to_allocvec(&input).expect("encode input");
        postcard::from_bytes(&bytes).expect("decode input")
    }

    #[test]
    fn wheel_preserves_smoothing_and_already_elapsed_time() {
        let age = Duration::from_millis(40);
        let stamp = Instant::now() - age;
        for smooth in [None, Some(stamp)] {
            let input = PageInput::Wheel {
                pointer: Pointer::default(),
                dx: 0.,
                dy: -72.,
                target: Some(42),
                smooth,
            };
            let PageInput::Wheel {
                smooth: decoded, ..
            } = round_trip(input)
            else {
                panic!("expected wheel");
            };
            assert_eq!(decoded.is_some(), smooth.is_some());
            if let Some(start) = decoded {
                assert!(start >= stamp && start.elapsed() >= age);
            }
        }
    }

    #[test]
    #[cfg(any(unix, windows))]
    fn file_picker_drag_and_clipboard_preserve_non_unicode_paths() {
        use std::ffi::OsString;
        use std::path::PathBuf;
        #[cfg(unix)]
        let name: OsString = std::os::unix::ffi::OsStringExt::from_vec(vec![0xff]);
        #[cfg(windows)]
        let name: OsString = std::os::windows::ffi::OsStringExt::from_wide(&[0xd800]);
        let paths = vec![PathBuf::from("图像.png"), PathBuf::from(name)];
        for input in [
            PageInput::Files {
                node: 7,
                paths: paths.clone(),
            },
            PageInput::Drag(DragInput::Enter {
                data: verve_dom::ExternalDrag {
                    files: paths.clone(),
                    ..Default::default()
                },
                pointer: Pointer::default(),
            }),
            PageInput::ClipboardContents {
                call: 12,
                data: verve_dom::ClipboardData {
                    files: paths.clone(),
                    ..Default::default()
                },
            },
        ] {
            let decoded = match round_trip(input) {
                PageInput::Files { paths, .. } => paths,
                PageInput::Drag(DragInput::Enter { data, .. }) => data.files,
                PageInput::ClipboardContents { data, .. } => data.files,
                _ => panic!("expected file input"),
            };
            assert_eq!(decoded, paths);
        }
    }
}
