//! 供不同 GUI 共用的 `<select>` 弹层模型。宿主收到 [`verve_page::PageView::open_select`]
//! 后用 [`Popup::from_page`] 打开，按 [`Popup::visible_rows`] 绘制。坐标为页面局部逻辑像素。
//! 通过 [`Outcome::apply`] 更新弹层并把返回的 [`PageInput::Choose`] 交给页面。
//!
//! 页面更新后用 [`Popup::refresh`] 跟随选项、位置与焦点。跨文档导航或窗口失去焦点
//! 时由宿主关闭弹层，避免将旧选项提交给新文档。

use std::sync::Arc;

use verve_dom::{NodeId, Rect, Snapshot, TypeAhead};
use verve_layout::{ControlKind, DisplayList, PaintItem, SelectOption};
use verve_page::PageInput;
use web_time::Instant;

#[cfg(feature = "gpui")]
mod gpui;
#[cfg(feature = "gpui")]
pub(crate) use self::gpui::{
    GREY, HIGHLIGHT, INK, WHITE, frame, layer, on_key, on_move, on_press, on_wheel, open_under,
    sync,
};

/// A row of the pop-up, in CSS pixels.
pub const ROW: f32 = 20.;
/// The most rows shown at once.
const MOST_ROWS: usize = 20;
/// The border of the pop-up on each side.
pub const EDGE: f32 = 1.;

/// A line of the pop-up: the heading of an `<optgroup>` or one option (its index in the options).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Row {
    Group(String),
    Option(usize),
}

/// What a key or a press did to the pop-up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// It stays open.
    Keep,
    /// It closes and nothing is chosen.
    Close,
    /// It closes and the option with this index is chosen.
    Choose(usize),
}

impl Outcome {
    /// 保留或关闭当前弹层。只有确认有效、可选的选项时才向页面发送输入。
    pub fn apply(self, popup: &mut Option<Popup>) -> Option<PageInput> {
        if self == Self::Keep {
            return None;
        }
        let popup = popup.take()?;
        if let Self::Choose(index) = self
            && popup
                .options
                .get(index)
                .is_some_and(|option| !option.disabled)
        {
            return Some(PageInput::Choose {
                select: popup.select,
                index,
            });
        }
        None
    }
}

/// The pop-up of one select.
#[derive(Clone, Debug)]
pub struct Popup {
    pub select: NodeId,
    pub options: Arc<[SelectOption]>,
    /// The select's box in the page's pixels, which the pop-up hangs from.
    anchor: Rect,
    viewport: (f32, f32),
    /// The pop-up's box, border included, in the page's pixels.
    pub rect: Rect,
    pub rows: Vec<Row>,
    /// The first row shown and how many.
    pub first: usize,
    pub shown: usize,
    /// The option under the pointer or the cursor.
    pub active: Option<usize>,
    /// Whether the keys moved the active option: Escape then chooses it.
    picked: bool,
    typing: TypeAhead,
}

/// The select `node` of the list, if it is a drop-down a person can open: its box in the window
/// and its options.
pub fn find(
    list: &DisplayList,
    node: NodeId,
    offset_of: &dyn Fn(NodeId) -> Option<[f32; 2]>,
) -> Option<(Rect, Arc<[SelectOption]>)> {
    list.placed(offset_of).into_iter().find_map(|placed| {
        let PaintItem::Control(ctrl) = placed.item else {
            return None;
        };
        let ControlKind::Select {
            options,
            list: None,
            ..
        } = &ctrl.kind
        else {
            return None;
        };
        (ctrl.node == node && !ctrl.look.disabled)
            .then(|| (placed.in_window(ctrl.bounds), Arc::clone(options)))
    })
}

impl Popup {
    /// 从当前文档与对应的绘制清单打开仍聚焦、可用且非空的下拉选择框。
    pub fn from_page(select: NodeId, snapshot: &Snapshot, list: &DisplayList) -> Option<Self> {
        Self::from_view(select, snapshot, list, snapshot.viewport, &|_| None, None)
    }

    /// 用同一文档的新帧更新弹层。返回 None 时关闭它。
    pub fn refresh(self, snapshot: &Snapshot, list: &DisplayList) -> Option<Self> {
        Self::from_view(
            self.select,
            snapshot,
            list,
            snapshot.viewport,
            &|_| None,
            Some(self),
        )
    }

    fn from_view(
        select: NodeId,
        snapshot: &Snapshot,
        list: &DisplayList,
        viewport: (f32, f32),
        offset_of: &dyn Fn(NodeId) -> Option<[f32; 2]>,
        previous: Option<Self>,
    ) -> Option<Self> {
        if snapshot.dom.focused != Some(select) {
            return None;
        }
        let (anchor, options) = find(list, select, offset_of)?;
        if options.is_empty() {
            return None;
        }
        Some(match previous {
            Some(popup) => popup.followed(options, anchor, viewport),
            None => Self::open(select, options, anchor, viewport),
        })
    }

    /// 当前可见的分组标题和选项。选项行的编号可直接索引 [`Popup::options`]。
    pub fn visible_rows(&self) -> &[Row] {
        let first = self.first.min(self.rows.len());
        let end = first.saturating_add(self.shown).min(self.rows.len());
        &self.rows[first..end]
    }

    /// The pop-up of `options` hanging from `anchor`, kept inside a page of `viewport` size: under
    /// the select, or over it when there is more room there, shorter and scrolling when neither
    /// has enough.
    pub fn open(
        select: NodeId,
        options: Arc<[SelectOption]>,
        anchor: Rect,
        viewport: (f32, f32),
    ) -> Self {
        let mut rows = Vec::new();
        let mut group: Option<&str> = None;
        for (index, option) in options.iter().enumerate() {
            if option.group.as_deref() != group {
                group = option.group.as_deref();
                rows.extend(group.map(|label| Row::Group(label.to_owned())));
            }
            rows.push(Row::Option(index));
        }
        let wanted = rows.len().min(MOST_ROWS);
        let fits = |room: f32| (((room - 2. * EDGE) / ROW).floor().max(1.) as usize).min(wanted);
        let below = viewport.1 - (anchor.y + anchor.height);
        let (shown, above) = if fits(below) == wanted || below >= anchor.y {
            (fits(below), false)
        } else {
            (fits(anchor.y), true)
        };
        let height = shown as f32 * ROW + 2. * EDGE;
        let width = (widest(&options) + 28.)
            .max(anchor.width)
            .min(viewport.0.max(0.));
        let x = anchor.x.min(viewport.0 - width).max(0.);
        let y = if above {
            anchor.y - height
        } else {
            anchor.y + anchor.height
        };
        let active = options.iter().position(|option| option.selected);
        let mut popup = Self {
            select,
            options,
            anchor,
            viewport,
            rect: Rect::new(x, y.max(0.), width, height),
            rows,
            first: 0,
            shown,
            active,
            picked: false,
            typing: TypeAhead::default(),
        };
        popup.show_active();
        popup
    }

    /// Whether the page point `(x, y)` is on the pop-up.
    pub fn contains(&self, x: f32, y: f32) -> bool {
        self.rect.contains(x, y)
    }

    /// The option row under the page point, if there is one.
    fn option_at(&self, x: f32, y: f32) -> Option<usize> {
        if !self.contains(x, y)
            || x < self.rect.x + EDGE
            || x >= self.rect.x + self.rect.width - EDGE
            || y < self.rect.y + EDGE
        {
            return None;
        }
        let row = ((y - self.rect.y - EDGE) / ROW).floor() as usize;
        match self.visible_rows().get(row)? {
            Row::Option(index) => Some(*index),
            Row::Group(_) => None,
        }
    }

    /// The pointer moved to the page point: the option under it, if a person can choose it,
    /// becomes the active one.
    pub fn hover(&mut self, x: f32, y: f32) {
        if let Some(index) = self.option_at(x, y)
            && !self.options[index].disabled
        {
            self.active = Some(index);
            self.picked = false;
        }
    }

    /// A press at the page point: on an option that can be chosen it chooses it, on the pop-up's
    /// border or a heading it does nothing, and anywhere else it closes the pop-up.
    pub fn press(&self, x: f32, y: f32) -> Outcome {
        if !self.contains(x, y) {
            return Outcome::Close;
        }
        match self.option_at(x, y) {
            Some(index) if !self.options[index].disabled => Outcome::Choose(index),
            _ => Outcome::Keep,
        }
    }

    /// The wheel turned by `lines` rows (positive scrolls down).
    pub fn scroll(&mut self, lines: i32) {
        let last = self.rows.len().saturating_sub(self.shown);
        self.first = self.first.saturating_add_signed(lines as isize).min(last);
    }

    /// Scrolls the least that shows the active option.
    fn show_active(&mut self) {
        let row = self
            .active
            .and_then(|a| self.rows.iter().position(|r| *r == Row::Option(a)));
        let Some(row) = row else {
            return;
        };
        if row < self.first {
            self.first = row;
        } else if row >= self.first + self.shown {
            self.first = row + 1 - self.shown;
        }
    }

    /// The enabled option `steps` away from the active one, stopping at the ends.
    fn step(&self, steps: i32) -> Option<usize> {
        let enabled: Vec<usize> = (0..self.options.len())
            .filter(|index| !self.options[*index].disabled)
            .collect();
        let last = enabled.len().checked_sub(1)? as i32;
        let at = self
            .active
            .and_then(|active| enabled.iter().position(|e| *e == active));
        let to = match at {
            Some(at) => (at as i32).saturating_add(steps).clamp(0, last),
            None if steps < 0 => last,
            None => 0,
        };
        enabled.get(to as usize).copied()
    }

    /// A key went down in the pop-up, named as the page names it (`key`), with Alt held or not.
    pub fn key(&mut self, key: &str, alt: bool, now: Instant) -> Outcome {
        let shown = self.shown as i32;
        let to = match key {
            "ArrowDown" if !alt => self.step(1),
            "ArrowUp" if !alt => self.step(-1),
            "PageDown" => self.step(shown - 1),
            "PageUp" => self.step(1 - shown),
            "Home" => self.step(i32::MIN),
            "End" => self.step(i32::MAX),
            "Escape" if !self.picked => return Outcome::Close,
            "Escape" | "F4" | "ArrowDown" | "ArrowUp" | "Enter" | "Tab" => {
                return self.active.map_or(Outcome::Close, Outcome::Choose);
            }
            " " if !self.typing.is_typing(now) => {
                return self.active.map_or(Outcome::Keep, Outcome::Choose);
            }
            text if text.chars().count() == 1 => self.type_ahead(text, now),
            _ => return Outcome::Keep,
        };
        if to.is_some() {
            self.active = to;
            self.picked = true;
            self.show_active();
        }
        Outcome::Keep
    }

    /// The enabled option a typed character leads to: the document's rule for a closed select
    /// ([`TypeAhead`]).
    fn type_ahead(&mut self, text: &str, now: Instant) -> Option<usize> {
        let options: Vec<(&str, bool)> = (self.options.iter())
            .map(|option| (option.label.as_str(), !option.disabled))
            .collect();
        self.typing.find(text, now, self.active, &options)
    }

    /// This pop-up after the page changed: the same one when the options and the select's place
    /// are, else one made for the new options and place that keeps the active option if it is
    /// still there.
    fn followed(self, options: Arc<[SelectOption]>, anchor: Rect, viewport: (f32, f32)) -> Self {
        if self.anchor == anchor
            && self.viewport == viewport
            && (Arc::ptr_eq(&self.options, &options) || *self.options == *options)
        {
            return self;
        }
        let mut now = Self::open(self.select, options, anchor, viewport);
        let keep = self
            .active
            .filter(|at| now.options.get(*at).is_some_and(|o| !o.disabled));
        if let Some(at) = keep {
            now.active = Some(at);
            now.picked = self.picked;
            now.show_active();
        }
        now
    }
}

/// How wide the widest label is, near enough: the pop-up has no font to measure with.
fn widest(options: &[SelectOption]) -> f32 {
    let longest = options.iter().map(|o| o.label.chars().count()).max();
    longest.unwrap_or(0) as f32 * 7.4
}

#[cfg(test)]
mod tests {
    use super::*;

    fn option(label: &str, selected: bool, disabled: bool) -> SelectOption {
        SelectOption {
            value: label.to_owned(),
            label: label.to_owned(),
            selected,
            disabled,
            group: None,
        }
    }

    fn fruit() -> Popup {
        let options: Arc<[SelectOption]> = Arc::from(vec![
            option("Apple", true, false),
            option("Banana", false, false),
            option("Blueberry", false, true),
            option("Cherry", false, false),
            option("Date", false, false),
        ]);
        Popup::open(7, options, Rect::new(10., 10., 80., 20.), (400., 300.))
    }

    fn press(popup: &mut Popup, key: &str) -> Outcome {
        popup.key(key, false, Instant::now())
    }

    #[test]
    fn a_published_select_accepts_one_choice_and_closes_when_focus_moves() {
        const STACK: usize = 16 << 20;
        std::thread::Builder::new()
            .stack_size(STACK)
            .spawn(|| {
                verve::set_thread_stack(STACK);
                let mut runtime = verve::Runtime::new();
                let document = verve_dom::install(&mut runtime, verve_dom::Options::default())
                    .expect("install DOM");
                runtime.eval(r#"
                    document.body.innerHTML = '<select id="s"><option value="a">A</option><option value="b">B</option></select><input id="other">';
                    document.getElementById('s').focus();
                "#).expect("focus select");
                let update = document.update();
                let mut layout = verve_layout::LayoutEngine::new(Arc::new(verve_layout::HeadlessMeasurer));
                layout.update(&update.snapshot, &update.changes);
                let list = layout.ensure_display_list();
                let node = update.snapshot.dom.focused.expect("focused select");
                let mut popup = Popup::from_page(node, &update.snapshot, &list);
                let current = popup.as_mut().expect("open popup");
                assert_eq!(current.visible_rows(), &[Row::Option(0), Row::Option(1)]);
                let moved = press(current, "ArrowDown");
                assert!(moved.apply(&mut popup).is_none());
                let current = popup.as_mut().expect("still open");
                let choose = press(current, "Enter");
                let input = choose.apply(&mut popup).expect("choose");
                assert!(popup.is_none() && choose.apply(&mut popup).is_none());
                verve_page::dispatch_person_input(&mut runtime, &document, input);
                let value = runtime.eval("document.getElementById('s').value").expect("value");
                assert_eq!(verve::native::text_of(&value, runtime.context()).expect("text"), "b");

                let popup = Popup::from_page(node, &update.snapshot, &list).expect("open again");
                runtime.eval("document.getElementById('other').focus()").expect("move focus");
                assert!(popup.refresh(&document.update().snapshot, &list).is_none());
            })
            .expect("page thread")
            .join()
            .expect("select interaction");
    }

    #[test]
    fn scrolling_and_resizing_never_expose_a_choice_through_the_border() {
        let original = fruit();
        let mut popup =
            original
                .clone()
                .followed(original.options.clone(), original.anchor, (60., 78.));
        assert_eq!(popup.rect.width, 60.);
        assert_eq!(popup.visible_rows(), &[Row::Option(0), Row::Option(1)]);
        let x = popup.rect.x + 5.;
        assert_eq!(popup.press(x, popup.rect.y), Outcome::Keep);
        popup.scroll(1);
        assert_eq!(
            popup.press(x, popup.rect.y + popup.rect.height - 0.5),
            Outcome::Keep
        );
        popup.scroll(i32::MAX);
        assert_eq!(popup.visible_rows(), &[Row::Option(3), Row::Option(4)]);
        popup.scroll(i32::MIN);
        assert_eq!(popup.first, 0);
        let mut popup = Some(popup);
        assert!(Outcome::Choose(2).apply(&mut popup).is_none());
        assert!(popup.is_none());
    }

    #[test]
    fn the_arrows_skip_disabled_options_and_stop_at_the_ends() {
        let mut popup = fruit();
        assert_eq!(popup.active, Some(0));
        press(&mut popup, "ArrowDown");
        assert_eq!(popup.active, Some(1));
        press(&mut popup, "ArrowDown");
        assert_eq!(popup.active, Some(3));
        press(&mut popup, "End");
        press(&mut popup, "ArrowDown");
        assert_eq!(popup.active, Some(4));
        press(&mut popup, "Home");
        press(&mut popup, "ArrowUp");
        assert_eq!(popup.active, Some(0));
    }

    #[test]
    fn enter_chooses_the_active_option_and_escape_does_after_the_keys_moved_it() {
        let mut popup = fruit();
        // Escape before anything moved chooses nothing; after the keys moved it, the option (a
        // hidden window of Electron 39.8.10 fired `input` and `change` for it).
        assert_eq!(press(&mut popup, "Escape"), Outcome::Close);
        press(&mut popup, "ArrowDown");
        assert_eq!(press(&mut popup, "Enter"), Outcome::Choose(1));
        assert_eq!(press(&mut popup, "Escape"), Outcome::Choose(1));
        let alt_down = popup.key("ArrowDown", true, Instant::now());
        assert_eq!(alt_down, Outcome::Choose(1));
        // The pointer moving the highlight is not the keys moving it.
        popup.hover(popup.rect.x + 5., popup.rect.y + EDGE + 0.5 * ROW);
        assert_eq!(press(&mut popup, "Escape"), Outcome::Close);
    }

    #[test]
    fn a_pop_up_follows_its_select_when_the_options_change() {
        let popup = fruit();
        let same = popup
            .clone()
            .followed(popup.options.clone(), popup.anchor, (400., 300.));
        assert_eq!(same.rect, popup.rect);
        let fewer: Arc<[SelectOption]> = Arc::from(vec![
            option("Apple", true, false),
            option("Banana", false, false),
        ]);
        let mut moved = fruit();
        press(&mut moved, "ArrowDown");
        let moved = moved.followed(fewer, popup.anchor, (400., 300.));
        assert_eq!((moved.options.len(), moved.active), (2, Some(1)));
    }

    #[test]
    fn a_letter_jumps_to_the_next_option_that_starts_with_it_and_letters_in_a_row_make_a_prefix() {
        let now = Instant::now();
        let mut popup = fruit();
        popup.key("b", false, now);
        assert_eq!(popup.active, Some(1));
        // The same letter again goes on to the next B, skipping the disabled one, and round.
        popup.key("b", false, now + std::time::Duration::from_millis(100));
        assert_eq!(popup.active, Some(1));
        let mut popup = fruit();
        popup.key("c", false, now);
        assert_eq!(popup.active, Some(3));
        // A second later it is a new word.
        popup.key("d", false, now + std::time::Duration::from_secs(2));
        assert_eq!(popup.active, Some(4));
    }

    #[test]
    fn a_press_chooses_an_option_closes_outside_and_ignores_a_disabled_one() {
        let popup = fruit();
        let (x, top) = (popup.rect.x + 5., popup.rect.y + EDGE);
        assert_eq!(popup.press(x, top + 1.5 * ROW), Outcome::Choose(1));
        assert_eq!(popup.press(x, top + 2.5 * ROW), Outcome::Keep);
        assert_eq!(popup.press(0., 0.), Outcome::Close);
    }

    #[test]
    fn the_popup_hangs_below_flips_above_and_scrolls_when_it_does_not_fit() {
        let many: Arc<[SelectOption]> = (0..30)
            .map(|i| option(&format!("item {i}"), i == 25, false))
            .collect();
        let anchor = Rect::new(10., 10., 80., 20.);
        let below = Popup::open(1, many.clone(), anchor, (400., 300.));
        assert_eq!((below.rect.y, below.shown), (30., 13));
        assert!(below.first <= 25 && 25 < below.first + below.shown);
        let low = Rect::new(10., 270., 80., 20.);
        let above = Popup::open(1, many, low, (400., 300.));
        assert_eq!(above.rect.y + above.rect.height, 270.);
        let few: Arc<[SelectOption]> = Arc::from(vec![option("a", true, false)]);
        let edge = Popup::open(1, few, Rect::new(380., 10., 20., 20.), (400., 300.));
        assert!(edge.rect.x + edge.rect.width <= 400.);
    }
}
