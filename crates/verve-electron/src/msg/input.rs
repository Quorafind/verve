//! What a person did to a window, as the page under it is told, and the view the shell reads back.

/// What a person did to the window, as the page under it is told.
#[derive(Clone, Debug)]
pub enum ToRendererInput {
    /// The page's viewport, in CSS pixels, and the window's scale factor.
    Viewport {
        width: f32,
        height: f32,
        scale: f32,
    },
    ColorScheme {
        dark: bool,
    },
    /// Deprecated and ignored: a page lays itself out on its own thread (`verve-layout`, P30), so
    /// no shell reports boxes. The variant is kept so that nothing that matches on it breaks.
    Layout(Vec<(verve_dom::NodeId, verve_dom::Rect)>),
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
    /// [`verve_layout::Smooth`], a frame at a time, from the instant the shell saw the notch (the
    /// shell and the renderer share a process, so one clock); otherwise it is made at once.
    Wheel {
        pointer: verve_dom::Pointer,
        dx: f32,
        dy: f32,
        target: Option<verve_dom::NodeId>,
        smooth: Option<std::time::Instant>,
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
    /// The page is drawn to a screen (`true`) or not: the window was hidden or minimized.
    Visibility(bool),
    /// What the clipboard held, in answer to [`crate::msg::ToShell::ReadClipboard`] `call`.
    ClipboardContents {
        call: u64,
        data: verve_dom::ClipboardData,
    },
    /// Files, text or markup are dragged in from the system (P24; P34 makes it from GPUI's
    /// file-drop events).
    Drag(DragInput),
    /// An option of a `<select>` was picked in the shell's popup: `index` is its place among the
    /// options the display list gives for the select (`SelectOption`, hidden ones left out), not
    /// its value, which two options may share. The page hears `input` and `change` unless the
    /// option is disabled or was the chosen already (P32).
    Choose {
        select: verve_dom::NodeId,
        index: usize,
    },
    /// The answer to a file input's dialog (`Request::ChooseFiles`): the files chosen, or none
    /// when it was dismissed (P32).
    Files {
        node: verve_dom::NodeId,
        paths: Vec<std::path::PathBuf>,
    },
    /// A value was chosen in the pop-up of a colour, date or time input (`value` as the input's
    /// `value` writes it): the page hears `input` and `change` unless it is the value already
    /// there (P32).
    Pick {
        node: verve_dom::NodeId,
        value: String,
    },
}

/// A drag from outside the window, as the shell sees it.
#[derive(Clone, Debug)]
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
pub enum PointerKind {
    Down,
    Up,
    Move,
    /// The pointer left the window: nothing is under it any more.
    Leave,
}

/// What the shell reads of a page to draw it: `Guest::View` of [`crate::RendererGuest`].
pub struct RendererView {
    /// The number of the last job the page ran, for whoever waits on one.
    pub applied: u64,
    /// The document as it is now, with what changed since the last view; `None` when nothing did.
    pub update: Option<verve_dom::Update>,
    /// Whether the page asked for an animation frame: send [`ToRendererInput::Frame`].
    pub wants_frame: bool,
    /// The containers a mouse wheel is still easing in the page: a container the shell predicts a
    /// wheel for that is not here once the page ran that wheel did not move (the page prevented
    /// it, or something else scrolled it), and the shell stops predicting.
    pub gliding: Vec<verve_dom::NodeId>,
    /// Not used: the renderer does not know where the pointer is. The shell reads the cursor from
    /// the display list's hitboxes and reports it itself (P32).
    pub cursor: Option<String>,
    /// Where a candidate window goes: the caret's box (P24/P32).
    pub ime_rect: Option<verve_dom::Rect>,
    /// What a drop from the system would do where the last [`ToRendererInput::Drag`] left it, for
    /// the shell's cursor; `None` when no drag is under way.
    pub drop_effect: Option<verve_dom::DropEffect>,
    /// The page laid out: what the shell draws. `None` for a page with no layout.
    pub display_list: Option<std::sync::Arc<verve_layout::DisplayList>>,
    /// The pictures the page has decoded, which the display list names by key (P35). The same
    /// `Arc` until a picture arrives or leaves.
    pub images: std::sync::Arc<verve_layout::ImageTable>,
    /// The drop-down `<select>` whose pop-up a person asked for with this view's input (a press
    /// `mousedown` did not prevent, F4, Alt+Up or Alt+Down, Space or Enter), for the shell to
    /// open from the list of the same view (P32).
    pub open_select: Option<verve_dom::NodeId>,
}
