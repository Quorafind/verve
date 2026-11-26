//! The optimistic echo (P32): what a person types into a single-line text field shows at once
//! while the page is busy, instead of when its script lets go.
//!
//! The shell keeps the inputs it sent to the field since the page last answered, each with the
//! job number [`verve_electron::Hub::input`] gave it. A view says how far the page has got
//! (`applied`), and the edits after it are applied again, on a [`Draft`] of the field as that view
//! has it, to draw the text and the caret: so nothing typed is lost or doubled whenever the page
//! catches up, and nothing is kept once it has. The field's font, size, baseline and colour are
//! those of the glyphs layout already drew for it.
//!
//! What is not echoed: a composition (the platform's marked text is drawn when the page has it:
//! the page is the one that knows what a commit makes of it), a `<textarea>`, a field with a
//! `maxlength` or a selection, any key that is not typing or the caret's keys, and a field that
//! has no glyphs drawn yet (no text and no placeholder: there is no font to take from it, so
//! nothing is shown until the page has answered once). Such an input stops the echo until the
//! page has caught up with it, so that what follows is not drawn from a view that does not hold
//! it (the edits already noted stay: they come before it in job order); so do a press or release of the pointer, a move with a button held (they change the
//! selection), and a key the main process was asked about first (`before-input-event`, job `0`),
//! which it passes on later as a job the shell never sees: the echo waits for the next input to
//! be run. A page that cancels the `keydown` is corrected when it catches up. The echo belongs
//! to one document: a new one (and a new isolate, whose jobs count from 1 again) starts with
//! none.

use std::sync::Arc;

use verve_dom::field::Draft;
use verve_dom::{Key, NodeId, Snapshot};
use verve_electron::msg::{PointerKind, ToRendererInput};
use verve_layout::{ControlKind, DisplayList, PaintItem, Rgba, TextMeasurer};

/// What a person's input does to a field's text and caret.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Edit {
    Insert(String),
    Backspace,
    Delete,
    Left,
    Right,
    Home,
    End,
}

impl Edit {
    /// What a key does to a field, when it does just that.
    fn of_key(key: &Key) -> Option<Self> {
        let chord = key.modifiers.ctrl || key.modifiers.alt || key.modifiers.meta;
        let typed = key.key.chars().count() == 1;
        if chord || (key.modifiers.shift && !typed) {
            return None;
        }
        Some(match key.key.as_str() {
            "Backspace" => Self::Backspace,
            "Delete" => Self::Delete,
            "ArrowLeft" => Self::Left,
            "ArrowRight" => Self::Right,
            "Home" => Self::Home,
            "End" => Self::End,
            text if typed && !text.chars().any(char::is_control) => Self::Insert(text.to_owned()),
            _ => return None,
        })
    }

    fn apply(&self, draft: &mut Draft) {
        match self {
            Self::Insert(text) => draft.insert(text),
            Self::Backspace => {
                draft.backspace();
            }
            Self::Delete => {
                draft.delete();
            }
            Self::Left => {
                draft.left();
            }
            Self::Right => {
                draft.right();
            }
            Self::Home => {
                draft.home();
            }
            Self::End => {
                draft.end();
            }
        }
    }
}

/// The inputs sent to the field `node` that the page may not have run yet.
#[derive(Default)]
pub(crate) struct Echo {
    node: Option<NodeId>,
    edits: Vec<(u64, Edit)>,
    /// Inputs up to this job were not echoed, so nothing is until the page has run them.
    /// [`UNKNOWN`] until the next input that has a number says which one that is.
    blocked_until: u64,
}

/// The job to wait for is not known yet: an input the main process passes on later was not given
/// a number here.
const UNKNOWN: u64 = u64::MAX;

impl Echo {
    /// An input was sent as job `job` (`0`: the main process was asked about it first, and passes
    /// it on later). `view` is the page as it last published, `applied` how far it had run then.
    /// Answers whether what is shown over the page changed.
    pub(crate) fn note(
        &mut self,
        input: &ToRendererInput,
        job: u64,
        (view, applied): (Option<&Snapshot>, u64),
    ) -> bool {
        let edit = match input {
            ToRendererInput::Key { down: true, key } => Edit::of_key(key),
            ToRendererInput::Text(text) if !text.is_empty() && !text.contains(['\n', '\r']) => {
                Some(Edit::Insert(text.clone()))
            }
            ToRendererInput::Key { down: false, .. } => return false,
            ToRendererInput::Text(_)
            | ToRendererInput::Composition(_)
            | ToRendererInput::Focus(_)
            | ToRendererInput::Pointer {
                kind: PointerKind::Down | PointerKind::Up,
                ..
            } => None,
            ToRendererInput::Pointer {
                kind: PointerKind::Move,
                pointer,
                ..
            } if pointer.buttons != 0 => None,
            _ => return false,
        };
        let before = (self.node, self.edits.len());
        let field = view.and_then(echoable);
        match (edit, field) {
            _ if job == 0 => self.block(UNKNOWN),
            _ if self.blocked_until == UNKNOWN => self.block(job),
            (Some(edit), Some(node)) if applied >= self.blocked_until => {
                if self.node != Some(node) {
                    self.edits.clear();
                    self.node = Some(node);
                }
                self.edits.push((job, edit));
            }
            _ => self.block(job),
        }
        before != (self.node, self.edits.len())
    }

    /// No edit is taken until the page has run job `job`. The edits already noted came before
    /// it in job order, so they stay: on a view that has not run `job` they are still right.
    fn block(&mut self, job: u64) {
        self.blocked_until = job;
    }

    /// The page ran everything up to `applied`: what it has run is no longer to be shown over it.
    /// Answers whether the echo changed.
    pub(crate) fn settle(&mut self, applied: u64) -> bool {
        let before = self.edits.len();
        self.edits.retain(|(job, _)| *job > applied);
        if self.edits.is_empty() {
            self.node = None;
        }
        before != self.edits.len()
    }

    /// An echo with one typed character noted for the field `node` as job `job`.
    #[cfg(test)]
    pub(crate) fn seeded(node: NodeId, job: u64) -> Self {
        Self {
            node: Some(node),
            edits: vec![(job, Edit::Insert("a".into()))],
            blocked_until: 0,
        }
    }

    /// Whether anything is to be shown over the page.
    pub(crate) fn active(&self) -> bool {
        !self.edits.is_empty()
    }

    /// `list` with the field's text and caret as the edits not yet run make them, when it can be
    /// drawn that way.
    pub(crate) fn over(
        &self,
        list: &DisplayList,
        view: &Snapshot,
        measurer: &dyn TextMeasurer,
    ) -> Option<DisplayList> {
        let node = self.node.filter(|node| echoable(view) == Some(*node))?;
        let mut draft = view.dom.get(node)?.draft.clone()?;
        for (_, edit) in &self.edits {
            edit.apply(&mut draft);
        }
        let kind = view.dom.get_attr(node, "type").unwrap_or_default();
        let password = kind.eq_ignore_ascii_case("password");
        redraw(list, (node, password), &draft, measurer)
    }
}

/// The field with the keyboard, if it is one that can be echoed: a single-line text `<input>`
/// with nothing selected, no `maxlength`, and neither read-only nor disabled.
fn echoable(snapshot: &Snapshot) -> Option<NodeId> {
    let node = crate::ime::editable_focus(snapshot)?;
    let dom = &snapshot.dom;
    let found = dom.get(node)?;
    let kind = dom
        .get_attr(node, "type")
        .unwrap_or_default()
        .to_ascii_lowercase();
    let typed = matches!(
        kind.as_str(),
        "" | "text" | "search" | "url" | "tel" | "email" | "password"
    );
    let draft = found.draft.as_ref()?;
    let plain = !draft.has_selection() && draft.marked().is_none();
    let free = found.attr("maxlength").is_none() && found.attr("disabled").is_none();
    (found.tag() == Some("input") && typed && plain && free).then_some(node)
}

/// What a placeholder is drawn in, which a typed character is not.
const PLACEHOLDER: Rgba = [117. / 255., 117. / 255., 117. / 255., 1.];
/// What a password shows for each character.
const BULLET: char = '\u{2022}';

/// `list` with the glyphs of the field `node` shaped again from `draft`, and its caret moved to
/// where the draft's is. The new glyphs take the place of the first of the field's own.
fn redraw(
    list: &DisplayList,
    (node, password): (NodeId, bool),
    draft: &Draft,
    measurer: &dyn TextMeasurer,
) -> Option<DisplayList> {
    let first = list
        .items
        .iter()
        .position(|item| matches!(item, PaintItem::Glyphs { node: n, .. } if *n == node))?;
    let PaintItem::Glyphs {
        origin,
        font,
        size,
        color,
        ..
    } = &list.items[first]
    else {
        return None;
    };
    let ink = list.items.iter().find_map(|item| match item {
        PaintItem::Control { node: n, look, .. } if *n == node => Some(look.color),
        _ => None,
    });
    let color = if *color == PLACEHOLDER {
        ink.unwrap_or(*color)
    } else {
        *color
    };
    let (shown, caret) = if password {
        let before = draft.text()[..draft.caret()].chars().count();
        let shown = BULLET.to_string().repeat(draft.text().chars().count());
        (shown, before * BULLET.len_utf8())
    } else {
        (draft.text().to_owned(), draft.caret())
    };
    let run = measurer.shape(&shown, *font, *size);
    let across = (run.glyphs.iter())
        .find(|glyph| glyph.byte as usize >= caret)
        .map_or(run.width, |glyph| glyph.x);
    let mut items = Vec::with_capacity(list.items.len());
    for (at, item) in list.items.iter().enumerate() {
        match item {
            PaintItem::Glyphs { node: n, .. } if *n == node => {
                if at == first && !shown.is_empty() {
                    items.push(PaintItem::Glyphs {
                        node,
                        origin: *origin,
                        font: run.font,
                        size: run.size,
                        color,
                        glyphs: Arc::clone(&run.glyphs),
                    });
                }
            }
            PaintItem::Control {
                node: n,
                kind: ControlKind::TextField { caret: Some(_), .. },
                ..
            } if *n == node => items.push(caret_at(item, origin[0] + across)),
            other => items.push(other.clone()),
        }
    }
    Some(DisplayList {
        items,
        ..list.clone()
    })
}

/// The text field item `item` with its caret `x` along its frame.
fn caret_at(item: &PaintItem, x: f32) -> PaintItem {
    let mut moved = item.clone();
    if let PaintItem::Control {
        kind: ControlKind::TextField {
            caret: Some(caret), ..
        },
        ..
    } = &mut moved
    {
        caret.x = x;
    }
    moved
}

#[cfg(test)]
mod tests {
    use verve_dom::Modifiers;

    use super::*;

    fn key(text: &str, ctrl: bool) -> Key {
        Key {
            key: text.to_owned(),
            code: String::new(),
            modifiers: Modifiers {
                ctrl,
                ..Modifiers::default()
            },
            repeat: false,
        }
    }

    #[test]
    fn typing_keys_edit_and_other_keys_are_not_edits() {
        assert_eq!(
            Edit::of_key(&key("a", false)),
            Some(Edit::Insert("a".into()))
        );
        assert_eq!(
            Edit::of_key(&key("Backspace", false)),
            Some(Edit::Backspace)
        );
        assert_eq!(Edit::of_key(&key("Enter", false)), None);
        assert_eq!(Edit::of_key(&key("a", true)), None);
    }

    #[test]
    fn what_the_page_has_run_is_not_shown_again_and_the_rest_is() {
        let mut echo = Echo {
            node: Some(1),
            edits: vec![
                (3, Edit::Insert("c".into())),
                (4, Edit::Insert("d".into())),
                (5, Edit::Backspace),
            ],
            blocked_until: 0,
        };
        // The page has run job 3: its field holds "abc", and only 4 and 5 are laid over it.
        assert!(echo.settle(3));
        assert_eq!(echo.edits.len(), 2);
        let mut draft = Draft::new("abc");
        for (_, edit) in &echo.edits {
            edit.apply(&mut draft);
        }
        assert_eq!((draft.text(), draft.caret()), ("abc", 3));
        // Once it has run them all, nothing is kept.
        assert!(echo.settle(5));
        assert!(!echo.active());
    }

    #[test]
    fn the_field_is_drawn_again_from_the_draft_with_its_caret_after_the_text() {
        use verve_dom::Rect;
        use verve_layout::{ControlLook, FontKey, HeadlessMeasurer};

        let (font, size, origin) = (FontKey(400 << 1), 10., [7., 14.]);
        let look = ControlLook {
            accent: [0., 0., 1., 1.],
            color: [0., 0., 0., 1.],
            disabled: false,
        };
        let field = |caret| PaintItem::Control {
            node: 1,
            bounds: Rect::new(0., 0., 100., 21.),
            kind: ControlKind::TextField {
                caret: Some(caret),
                marked: Vec::new(),
                multiline: false,
                focused: true,
            },
            look: look.clone(),
        };
        let list = DisplayList {
            items: vec![
                PaintItem::Glyphs {
                    node: 1,
                    origin,
                    font,
                    size,
                    color: PLACEHOLDER,
                    glyphs: Arc::from(Vec::new()),
                },
                field(Rect::new(7., 3., 0., 15.)),
            ],
            ..DisplayList::default()
        };
        let mut draft = Draft::new("ab");
        draft.insert("c");
        let drawn = redraw(&list, (1, false), &draft, &HeadlessMeasurer).expect("a field to draw");
        let [
            PaintItem::Glyphs { glyphs, color, .. },
            PaintItem::Control { kind, .. },
        ] = &drawn.items[..]
        else {
            panic!("{:?}", drawn.items);
        };
        // Three glyphs, in the field's own colour and not the placeholder's.
        assert_eq!((glyphs.len(), *color), (3, look.color));
        let ControlKind::TextField {
            caret: Some(caret), ..
        } = kind
        else {
            panic!("{kind:?}");
        };
        let width = HeadlessMeasurer.shape("abc", font, size).width;
        assert_eq!(caret.x, origin[0] + width);
    }

    #[test]
    fn an_input_that_is_not_echoed_blocks_the_echo_until_the_page_has_run_it() {
        let mut echo = Echo::default();
        let composing = ToRendererInput::Composition(verve_electron::msg::CompositionEvent::Cancel);
        assert!(!echo.note(&composing, 7, (None, 0)));
        assert_eq!(echo.blocked_until, 7);
        assert!(!echo.active());
    }

    #[test]
    fn a_key_the_main_process_was_asked_about_blocks_until_the_next_input_has_run() {
        let typed = |text: &str| ToRendererInput::Text(text.to_owned());
        let mut echo = Echo {
            node: Some(1),
            edits: vec![(3, Edit::Insert("c".into()))],
            blocked_until: 0,
        };
        // Job 0 is a key that comes later as a job the shell never sees: it is not echoed, and
        // what was typed before it stays shown until the page has it.
        assert!(!echo.note(&typed("d"), 0, (None, 3)));
        assert!(echo.active());
        assert_eq!(echo.blocked_until, UNKNOWN);
        // The next numbered input says what to wait for, and is not echoed itself.
        assert!(!echo.note(&typed("e"), 6, (None, 3)));
        assert_eq!(echo.blocked_until, 6);
    }

    #[test]
    fn a_pointer_press_release_or_drag_stops_the_echo_but_a_hover_does_not() {
        use verve_dom::Pointer;

        let pointer = |kind, buttons| ToRendererInput::Pointer {
            kind,
            pointer: Pointer {
                buttons,
                ..Pointer::default()
            },
            target: None,
        };
        let mut echo = Echo::default();
        for (kind, buttons) in [
            (PointerKind::Down, 1),
            (PointerKind::Up, 0),
            (PointerKind::Move, 1),
        ] {
            echo.blocked_until = 0;
            echo.note(&pointer(kind, buttons), 9, (None, 0));
            assert_eq!(echo.blocked_until, 9, "{kind:?}");
        }
        echo.blocked_until = 0;
        echo.note(&pointer(PointerKind::Move, 0), 10, (None, 0));
        assert_eq!(echo.blocked_until, 0);
    }
}
