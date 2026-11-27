//! The pop-ups of `<input type=color|date|time|datetime-local>`: a grid of colours with a hex
//! row, a month calendar, a list of times. Drawn in the window over the page, chosen from with the
//! pointer and the keys; what is chosen goes back as
//! [`ToRendererInput::Pick`](verve_electron::msg::ToRendererInput) in the way the input writes
//! its `value`.
//!
//! The model ([`Picker`]) is plain data and functions, so that a test can press keys at it with no
//! window. The document decides when one opens (a click: [`verve_dom::Document::take_open_select`])
//! and [`crate::popup`] gives it the pointer and the keys with the same lifetime as a drop-down's.
//! Chromium's own pop-ups were not seen (a hidden window shows none), so the look is Verve's.

use verve_dom::{NodeId, Rect};
use verve_layout::{ControlKind, DateKind, DisplayList, PaintItem};

use crate::dom_view::DomState;

/// The border of the pop-up on each side.
const EDGE: f32 = 1.;
/// The side of a swatch with the gap after it.
const SWATCH: f32 = 22.;
const SWATCHES: usize = 8;
const SWATCH_ROWS: usize = 5;
/// A day of the calendar: its width and height.
const DAY: (f32, f32) = (30., 26.);
/// A row of the list of times, and how many are shown.
const ROW: f32 = 22.;
const MOST_ROWS: usize = 8;
const INK: u32 = 0x0000_0000;
const GREY: u32 = 0x0080_8080;
const ACCENT: u32 = 0x0000_78d7;
const WHITE: u32 = 0x00ff_ffff;
const MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

/// A day of the proleptic Gregorian calendar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Ymd {
    pub year: i32,
    pub month: u32,
    pub day: u32,
}

impl Ymd {
    pub(crate) fn new(year: i32, month: u32, day: u32) -> Self {
        Self { year, month, day }
    }

    /// The day written as a date input writes its value, or `None` for text that is not one.
    fn parse(text: &str) -> Option<Self> {
        let mut parts = text.splitn(3, '-');
        let (year, month, day) = (parts.next()?, parts.next()?, parts.next()?);
        let (year, month, day) = (year.parse().ok()?, month.parse().ok()?, day.parse().ok()?);
        (year > 0 && (1..=12).contains(&month) && day >= 1 && day <= days_in(year, month))
            .then_some(Self::new(year, month, day))
    }

    fn text(self) -> String {
        format!("{:04}-{:02}-{:02}", self.year, self.month, self.day)
    }

    /// Days since 1970-01-01.
    fn days(self) -> i64 {
        let year = i64::from(self.year) - i64::from(self.month <= 2);
        let era = year.div_euclid(400);
        let yoe = year - era * 400;
        let doy = (153 * i64::from((self.month + 9) % 12) + 2) / 5 + i64::from(self.day) - 1;
        let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
        era * 146_097 + doe - 719_468
    }

    fn from_days(days: i64) -> Self {
        let z = days + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z - era * 146_097;
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
        let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
        let year = (yoe + era * 400) as i32 + i32::from(month <= 2);
        Self::new(year, month, day)
    }

    /// 0 for Sunday.
    fn weekday(self) -> i64 {
        (self.days() + 4).rem_euclid(7)
    }

    /// The day `n` days away.
    fn plus_days(self, n: i64) -> Self {
        Self::from_days(self.days() + n)
    }

    /// The same day `n` months away, or the last day of that month when it has no such day.
    fn plus_months(self, n: i32) -> Self {
        let index = self.year * 12 + self.month as i32 - 1 + n;
        let (year, month) = (index.div_euclid(12).max(1), index.rem_euclid(12) as u32 + 1);
        Self::new(year, month, self.day.min(days_in(year, month)))
    }

    /// Today, by the system clock.
    pub(crate) fn today() -> Self {
        let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
        Self::from_days(since.map_or(0, |d| d.as_secs() / 86_400) as i64)
    }
}

fn days_in(year: i32, month: u32) -> u32 {
    match month {
        2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// What a key or a press did to the pop-up.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    Keep,
    Close,
    /// It closes and this value is chosen.
    Pick(String),
}

/// What a pop-up is showing.
#[derive(Clone, Debug)]
enum Body {
    Color {
        /// The swatch the keys are on, if any.
        at: Option<usize>,
        /// The six hex digits the row shows, and whether they were typed.
        hex: String,
        typed: bool,
    },
    Date {
        /// The month the grid shows, as its first day.
        shown: Ymd,
        /// The day the keys are on.
        cursor: Ymd,
        chosen: Option<Ymd>,
        today: Ymd,
        /// The time of a `datetime-local` (`HH:MM`); `None` for a plain date.
        time: Option<String>,
    },
    Time {
        rows: Vec<String>,
        first: usize,
        active: usize,
    },
}

/// What a control that opens a pop-up holds.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Opening {
    Color([u8; 3]),
    Date(DateKind, String),
    Time(String),
}

/// The pop-up of one input.
#[derive(Clone, Debug)]
pub(crate) struct Picker {
    pub node: NodeId,
    anchor: Rect,
    /// The pop-up's box, border included, in the page's pixels.
    pub rect: Rect,
    body: Body,
}

/// What a cell does when it is pressed.
#[derive(Clone, Debug, PartialEq)]
enum Act {
    None,
    Swatch(usize),
    Day(Ymd),
    Month(i32),
    Row(usize),
}

/// A thing drawn in the pop-up, inside its border.
#[derive(Clone, Debug)]
pub(crate) struct Cell {
    pub rect: Rect,
    pub text: String,
    pub back: Option<u32>,
    pub ink: u32,
    pub ring: bool,
    act: Act,
}

impl Cell {
    fn new(rect: [f32; 4], text: &str, act: Act) -> Self {
        let rect = Rect::new(rect[0], rect[1], rect[2], rect[3]);
        Self {
            rect,
            text: text.to_owned(),
            back: None,
            ink: INK,
            ring: false,
            act,
        }
    }
}

/// The colour of a swatch of the grid: a row of greys and four rows of eight hues.
pub(crate) fn swatch(index: usize) -> [u8; 3] {
    let (row, col) = (index / SWATCHES, index % SWATCHES);
    if row == 0 {
        let grey = (col as f32 * 255. / (SWATCHES - 1) as f32).round() as u8;
        return [grey; 3];
    }
    let lightness = [0.8, 0.65, 0.5, 0.35][row - 1];
    let hue = col as f32 * 45.;
    let chroma = (1. - (2. * lightness - 1.0_f32).abs()) * 0.9;
    let x = chroma * (1. - ((hue / 60.) % 2. - 1.).abs());
    let (r, g, b) = match (hue / 60.) as u32 {
        0 => (chroma, x, 0.),
        1 => (x, chroma, 0.),
        2 => (0., chroma, x),
        3 => (0., x, chroma),
        4 => (x, 0., chroma),
        _ => (chroma, 0., x),
    };
    let m = lightness - chroma / 2.;
    [r, g, b].map(|c| ((c + m) * 255.).round() as u8)
}

fn rgb_hex(rgb: [u8; 3]) -> String {
    rgb.iter().map(|c| format!("{c:02x}")).collect()
}

/// Whether `value` is a time of day as the page writes it: `HH:MM`, and `:SS` and `.fff` after it.
fn is_clock(value: &str) -> bool {
    let digits = |text: &str| text.bytes().all(|b| b.is_ascii_digit());
    let (clock, fraction) = value.split_once('.').unwrap_or((value, ""));
    let shape = match clock.len() {
        5 => clock.as_bytes()[2] == b':',
        8 => clock.as_bytes()[2] == b':' && clock.as_bytes()[5] == b':',
        _ => false,
    };
    let fraction = fraction.is_empty() && !value.contains('.')
        || (1..=3).contains(&fraction.len()) && digits(fraction);
    let number = |at: usize| clock.get(at..at + 2).and_then(|t| t.parse::<u32>().ok());
    shape
        && fraction
        && number(0).is_some_and(|h| h < 24)
        && number(3).is_some_and(|m| m < 60)
        && (clock.len() == 5 || number(6).is_some_and(|s| s < 60))
        && clock
            .bytes()
            .filter(|b| *b != b':')
            .all(|b| b.is_ascii_digit())
}

/// A time as the pop-up shows it (`1:05 PM`) from the way the page writes it (`13:05`).
fn clock_label(value: &str) -> String {
    let hour: u32 = value.get(..2).and_then(|h| h.parse().ok()).unwrap_or(0);
    let pm = if hour >= 12 { "PM" } else { "AM" };
    let minute = value.get(3..).unwrap_or("00");
    format!("{}:{minute} {pm}", (hour + 11) % 12 + 1)
}

/// The size inside the border, and what the pop-up of `opening` shows.
fn body_of(opening: &Opening, today: Ymd) -> (Body, (f32, f32)) {
    match opening {
        Opening::Color(rgb) => {
            let at = (0..SWATCHES * SWATCH_ROWS).find(|i| swatch(*i) == *rgb);
            let body = Body::Color {
                at,
                hex: rgb_hex(*rgb),
                typed: false,
            };
            (
                body,
                (
                    SWATCHES as f32 * SWATCH + 10.,
                    SWATCH_ROWS as f32 * SWATCH + 38.,
                ),
            )
        }
        Opening::Date(kind, value) => {
            let (date, time) = match kind {
                DateKind::DateTimeLocal => {
                    let (date, time) = value.split_once('T').unwrap_or((value, ""));
                    // The time of day stays as the page wrote it, seconds included.
                    let time = if is_clock(time) { time } else { "00:00" };
                    (date, Some(time.to_owned()))
                }
                _ => (value.as_str(), None),
            };
            let chosen = Ymd::parse(date);
            let cursor = chosen.unwrap_or(today);
            let body = Body::Date {
                shown: Ymd::new(cursor.year, cursor.month, 1),
                cursor,
                chosen,
                today,
                time,
            };
            (body, (7. * DAY.0 + 16., 56. + 6. * DAY.1 + 8.))
        }
        Opening::Time(value) => {
            let mut rows: Vec<String> = (0..48)
                .map(|i| format!("{:02}:{:02}", i / 2, i % 2 * 30))
                .collect();
            if is_clock(value) && !rows.contains(value) {
                rows.push(value.clone());
                rows.sort();
            }
            let active = rows.iter().position(|r| r == value).unwrap_or(24);
            let shown = rows.len().min(MOST_ROWS);
            let mut body = Body::Time {
                rows,
                first: 0,
                active,
            };
            reveal(&mut body, shown);
            (body, (104., shown as f32 * ROW))
        }
    }
}

impl Picker {
    /// The pop-up of `opening` hanging from `anchor`, kept inside a page of `viewport` size: under
    /// the input, or over it when there is more room there.
    pub(crate) fn open(
        node: NodeId,
        opening: &Opening,
        anchor: Rect,
        viewport: (f32, f32),
        today: Ymd,
    ) -> Self {
        let (body, size) = body_of(opening, today);
        let (width, height) = (size.0 + 2. * EDGE, size.1 + 2. * EDGE);
        let below = viewport.1 - (anchor.y + anchor.height);
        let y = if below >= height || below >= anchor.y {
            anchor.y + anchor.height
        } else {
            anchor.y - height
        };
        let x = anchor.x.min(viewport.0 - width).max(0.);
        Self {
            node,
            anchor,
            rect: Rect::new(x, y.max(0.), width, height),
            body,
        }
    }

    /// Whether the page point `(x, y)` is on the pop-up.
    pub(crate) fn contains(&self, x: f32, y: f32) -> bool {
        self.rect.contains(x, y)
    }

    fn shown_rows(&self) -> usize {
        match &self.body {
            Body::Time { rows, .. } => rows.len().min(MOST_ROWS),
            _ => 0,
        }
    }

    /// Everything the pop-up draws and answers presses on, in its own pixels (inside the border).
    pub(crate) fn cells(&self) -> Vec<Cell> {
        match &self.body {
            Body::Color {
                at,
                hex: digits,
                typed,
            } => {
                let mut cells: Vec<Cell> = (0..SWATCHES * SWATCH_ROWS)
                    .map(|index| {
                        let [r, g, b] = swatch(index);
                        let x = 5. + (index % SWATCHES) as f32 * SWATCH;
                        let y = 5. + (index / SWATCHES) as f32 * SWATCH;
                        let mut cell =
                            Cell::new([x, y, SWATCH - 2., SWATCH - 2.], "", Act::Swatch(index));
                        cell.back = Some(u32::from_be_bytes([0, r, g, b]));
                        cell.ring = *at == Some(index);
                        cell
                    })
                    .collect();
                let y = 5. + SWATCH_ROWS as f32 * SWATCH + 4.;
                let width = SWATCHES as f32 * SWATCH - 2.;
                let mut row = Cell::new([5., y, width, 22.], &format!("#{digits}"), Act::None);
                row.ring = *typed;
                cells.push(row);
                cells
            }
            Body::Date {
                shown,
                cursor,
                chosen,
                today,
                ..
            } => self.month_cells(*shown, *cursor, *chosen, *today),
            Body::Time {
                rows,
                first,
                active,
            } => (rows.iter().enumerate())
                .skip(*first)
                .take(MOST_ROWS)
                .map(|(i, value)| {
                    let mut cell = Cell::new(
                        [0., (i - first) as f32 * ROW, 104., ROW],
                        &clock_label(value),
                        Act::Row(i),
                    );
                    if i == *active {
                        (cell.back, cell.ink) = (Some(ACCENT), WHITE);
                    }
                    cell
                })
                .collect(),
        }
    }

    /// The month calendar: the buttons and title, the weekdays, six weeks of days.
    fn month_cells(&self, shown: Ymd, cursor: Ymd, chosen: Option<Ymd>, today: Ymd) -> Vec<Cell> {
        let title = format!("{} {}", MONTHS[shown.month as usize - 1], shown.year);
        let mut cells = vec![
            Cell::new([8., 8., 28., 24.], "\u{2039}", Act::Month(-1)),
            Cell::new([36., 8., 7. * DAY.0 - 56., 24.], &title, Act::None),
            Cell::new(
                [8. + 7. * DAY.0 - 28., 8., 28., 24.],
                "\u{203a}",
                Act::Month(1),
            ),
        ];
        for (i, name) in ["Su", "Mo", "Tu", "We", "Th", "Fr", "Sa"]
            .iter()
            .enumerate()
        {
            let mut cell = Cell::new([8. + i as f32 * DAY.0, 34., DAY.0, 20.], name, Act::None);
            cell.ink = GREY;
            cells.push(cell);
        }
        let first = shown.plus_days(-shown.weekday());
        for i in 0..42 {
            let day = first.plus_days(i);
            let (x, y) = (8. + (i % 7) as f32 * DAY.0, 56. + (i / 7) as f32 * DAY.1);
            let mut cell = Cell::new([x, y, DAY.0, DAY.1], &day.day.to_string(), Act::Day(day));
            match (Some(day) == chosen, day.month == shown.month) {
                (true, _) => (cell.back, cell.ink) = (Some(ACCENT), WHITE),
                (_, false) => cell.ink = GREY,
                _ => {}
            }
            // The day the keys are on, and today, are ringed.
            cell.ring = day == cursor || day == today;
            cells.push(cell);
        }
        cells
    }

    fn at(&self, x: f32, y: f32) -> Option<Act> {
        let (x, y) = (x - self.rect.x - EDGE, y - self.rect.y - EDGE);
        (self.cells().into_iter())
            .rev()
            .find(|c| c.rect.contains(x, y))
            .map(|c| c.act)
    }

    /// The value an action of a cell chooses, if it chooses one.
    fn picked(&self, act: &Act) -> Option<String> {
        match (&self.body, act) {
            (Body::Color { .. }, Act::Swatch(i)) => Some(format!("#{}", rgb_hex(swatch(*i)))),
            (Body::Date { time, .. }, Act::Day(day)) => Some(date_value(*day, time.as_deref())),
            (Body::Time { rows, .. }, Act::Row(i)) => rows.get(*i).cloned(),
            _ => None,
        }
    }

    /// The pointer moved to the page point: a time row under it becomes the active one.
    pub(crate) fn hover(&mut self, x: f32, y: f32) {
        if let Some(Act::Row(row)) = self.at(x, y)
            && let Body::Time { active, .. } = &mut self.body
        {
            *active = row;
        }
    }

    /// A press at the page point: on a cell that chooses it chooses, on a month button it turns
    /// the month, anywhere else on the pop-up it does nothing, and off it it closes the pop-up.
    pub(crate) fn press(&mut self, x: f32, y: f32) -> Outcome {
        if !self.contains(x, y) {
            return Outcome::Close;
        }
        let Some(act) = self.at(x, y) else {
            return Outcome::Keep;
        };
        if let (Act::Month(by), Body::Date { shown, .. }) = (&act, &mut self.body) {
            *shown = shown.plus_months(*by);
            return Outcome::Keep;
        }
        self.picked(&act).map_or(Outcome::Keep, Outcome::Pick)
    }

    /// The wheel turned by `lines` rows (positive scrolls down): the list of times scrolls.
    pub(crate) fn scroll(&mut self, lines: i32) {
        let shown = self.shown_rows();
        if let Body::Time { rows, first, .. } = &mut self.body {
            let last = rows.len().saturating_sub(shown) as i32;
            *first = (*first as i32 + lines).clamp(0, last) as usize;
        }
    }

    /// A key went down in the pop-up, named as the page names it.
    pub(crate) fn key(&mut self, key: &str) -> Outcome {
        if key == "Escape" || key == "Tab" {
            return Outcome::Close;
        }
        let shown = self.shown_rows();
        let outcome = match &mut self.body {
            Body::Color { at, hex, typed } => color_key(key, at, hex, typed),
            Body::Date {
                shown,
                cursor,
                time,
                ..
            } => date_key(key, shown, cursor, time.as_deref()),
            Body::Time { rows, active, .. } => time_key(key, rows, active, shown),
        };
        reveal(&mut self.body, shown);
        outcome
    }
}

fn date_value(day: Ymd, time: Option<&str>) -> String {
    time.map_or_else(|| day.text(), |time| format!("{}T{time}", day.text()))
}

fn color_key(key: &str, at: &mut Option<usize>, digits: &mut String, typed: &mut bool) -> Outcome {
    let by = match key {
        "ArrowLeft" => -1,
        "ArrowRight" => 1,
        "ArrowUp" => -(SWATCHES as i32),
        "ArrowDown" => SWATCHES as i32,
        "Enter" | " " if digits.len() == 6 => return Outcome::Pick(format!("#{digits}")),
        "Backspace" => {
            if *typed {
                digits.pop();
            }
            return Outcome::Keep;
        }
        text if text.len() == 1 && text.as_bytes()[0].is_ascii_hexdigit() => {
            if !std::mem::replace(typed, true) {
                digits.clear();
            }
            if digits.len() < 6 {
                digits.push(text.to_ascii_lowercase().as_bytes()[0] as char);
            }
            return Outcome::Keep;
        }
        _ => return Outcome::Keep,
    };
    let last = (SWATCHES * SWATCH_ROWS) as i32 - 1;
    let next = at.map_or(0, |i| (i as i32 + by).clamp(0, last) as usize);
    *at = Some(next);
    *digits = rgb_hex(swatch(next));
    *typed = false;
    Outcome::Keep
}

fn date_key(key: &str, month: &mut Ymd, cursor: &mut Ymd, time: Option<&str>) -> Outcome {
    let moved = match key {
        "ArrowLeft" => cursor.plus_days(-1),
        "ArrowRight" => cursor.plus_days(1),
        "ArrowUp" => cursor.plus_days(-7),
        "ArrowDown" => cursor.plus_days(7),
        "PageUp" => cursor.plus_months(-1),
        "PageDown" => cursor.plus_months(1),
        "Enter" | " " => return Outcome::Pick(date_value(*cursor, time)),
        _ => return Outcome::Keep,
    };
    *cursor = moved;
    *month = Ymd::new(moved.year, moved.month, 1);
    Outcome::Keep
}

fn time_key(key: &str, rows: &[String], active: &mut usize, shown: usize) -> Outcome {
    let (last, page) = (rows.len() as i32 - 1, shown as i32 - 1);
    let at = *active as i32;
    let to = match key {
        "ArrowUp" => at - 1,
        "ArrowDown" => at + 1,
        "PageUp" => at - page,
        "PageDown" => at + page,
        "Home" => 0,
        "End" => last,
        "Enter" | " " => {
            return rows
                .get(*active)
                .cloned()
                .map_or(Outcome::Keep, Outcome::Pick);
        }
        _ => return Outcome::Keep,
    };
    *active = to.clamp(0, last) as usize;
    Outcome::Keep
}

/// Scrolls the list of times the least that shows its active row.
fn reveal(body: &mut Body, shown: usize) {
    if let Body::Time { first, active, .. } = body {
        if *active < *first {
            *first = *active;
        } else if *active >= *first + shown {
            *first = *active + 1 - shown;
        }
    }
}

/// The colour, date or time input `node` of the list, if a person can use it: its box in the
/// window and what it holds.
pub(crate) fn find(
    list: &DisplayList,
    node: NodeId,
    offset_of: &dyn Fn(NodeId) -> Option<[f32; 2]>,
) -> Option<(Rect, Opening)> {
    list.placed(offset_of).into_iter().find_map(|placed| {
        let PaintItem::Control {
            node: found,
            bounds,
            kind,
            look,
        } = placed.item
        else {
            return None;
        };
        if *found != node || look.disabled {
            return None;
        }
        let opening = match kind {
            ControlKind::Color { value } => {
                Opening::Color([0, 1, 2].map(|i| (value[i] * 255.).round() as u8))
            }
            ControlKind::Date {
                kind: DateKind::Time,
                value,
            } => Opening::Time(value.clone()),
            ControlKind::Date { kind, value } => Opening::Date(*kind, value.clone()),
            _ => return None,
        };
        Some((placed.in_window(*bounds), opening))
    })
}

/// Opens the pop-up of the input `node` if it is one a person can use and has the focus. Answers
/// whether it opened.
pub(crate) fn open_under(state: &mut DomState, node: NodeId) -> bool {
    let focused = (state.snapshot.as_ref()).and_then(|snapshot| snapshot.dom.focused);
    let Some(list) = state.list.clone() else {
        return false;
    };
    let predicted = &state.predicted;
    match find(&list, node, &|n| predicted.get(&n).copied()) {
        Some((anchor, opening)) if focused == Some(node) => {
            let today = Ymd::today();
            state.pick = Some(Picker::open(node, &opening, anchor, state.viewport, today));
            true
        }
        _ => false,
    }
}

/// The page changed under an open pop-up: it follows its input to where it is now, and closes when
/// the input is gone, disabled or without the focus.
pub(crate) fn sync(state: &mut DomState) {
    let Some(mut open) = state.pick.take() else {
        return;
    };
    let focused = (state.snapshot.as_ref()).and_then(|snapshot| snapshot.dom.focused);
    let Some(list) = state.list.clone() else {
        return;
    };
    let predicted = &state.predicted;
    if let Some((anchor, _)) = find(&list, open.node, &|n| predicted.get(&n).copied())
        && focused == Some(open.node)
    {
        open.rect.x += anchor.x - open.anchor.x;
        open.rect.y += anchor.y - open.anchor.y;
        open.anchor = anchor;
        state.pick = Some(open);
    }
}

/// Applies what a person did to the pop-up: closes it, and tells the page what was chosen.
fn settle(state: &mut DomState, outcome: Outcome) {
    match outcome {
        Outcome::Keep => {}
        Outcome::Close => state.pick = None,
        Outcome::Pick(value) => {
            if let Some(open) = state.pick.take()
                && let Some(tell) = &state.tell
            {
                tell(verve_electron::msg::ToRendererInput::Pick {
                    node: open.node,
                    value,
                });
            }
        }
    }
}

/// A press while a value pop-up is open: it takes it. Answers whether one was open.
pub(crate) fn on_press(state: &mut DomState, x: f32, y: f32) -> bool {
    let Some(open) = &mut state.pick else {
        return false;
    };
    let outcome = open.press(x, y);
    settle(state, outcome);
    true
}

/// The pointer moved while one is open. Answers whether one was.
pub(crate) fn on_move(state: &mut DomState, x: f32, y: f32) -> bool {
    let Some(open) = &mut state.pick else {
        return false;
    };
    open.hover(x, y);
    true
}

/// A key while one is open goes to it. Answers whether one was open.
pub(crate) fn on_key(state: &mut DomState, key: &verve_dom::Key, down: bool) -> bool {
    let Some(open) = &mut state.pick else {
        return false;
    };
    if down {
        let outcome = open.key(&key.key);
        settle(state, outcome);
    }
    true
}

/// The wheel over the page point: an open list of times scrolls when the point is on it.
pub(crate) fn on_wheel(state: &mut DomState, (x, y): (f32, f32), lines: i32) -> bool {
    let Some(open) = &mut state.pick else {
        return false;
    };
    if !open.contains(x, y) {
        return false;
    }
    open.scroll(lines);
    true
}

/// The layer that draws the pop-up over the page: a bordered white box of its cells.
pub(crate) fn layer(open: &Picker) -> impl gpui::IntoElement + use<> {
    use gpui::{ParentElement as _, Styled as _, deferred, div, px, rgb};
    let cells: Vec<_> = (open.cells().into_iter())
        .map(|c| {
            let mut one = div()
                .absolute()
                .left(px(c.rect.x))
                .top(px(c.rect.y))
                .w(px(c.rect.width))
                .h(px(c.rect.height))
                .flex()
                .items_center()
                .justify_center()
                .text_color(rgb(c.ink))
                .child(c.text);
            if let Some(back) = c.back {
                one = one.bg(rgb(back));
            }
            if c.ring {
                one = one.border_1().border_color(rgb(ACCENT));
            }
            one
        })
        .collect();
    let boxed = div()
        .absolute()
        .left(px(open.rect.x))
        .top(px(open.rect.y))
        .w(px(open.rect.width))
        .h(px(open.rect.height))
        .bg(rgb(WHITE))
        .border_1()
        .border_color(rgb(0x0076_7676))
        .text_size(px(13.3333))
        .overflow_hidden()
        .child(div().relative().size_full().children(cells));
    deferred(boxed).with_priority(100)
}

#[cfg(test)]
mod tests {
    use super::*;

    const WINDOW: (f32, f32) = (800., 600.);
    const TODAY: Ymd = Ymd {
        year: 2021,
        month: 6,
        day: 15,
    };

    fn anchor() -> Rect {
        Rect::new(10., 10., 116., 21.)
    }

    fn open(opening: Opening) -> Picker {
        Picker::open(7, &opening, anchor(), WINDOW, TODAY)
    }

    fn date(value: &str, kind: DateKind) -> Picker {
        open(Opening::Date(kind, value.into()))
    }

    fn center(open: &Picker, text: &str) -> (f32, f32) {
        let cell = (open.cells().into_iter())
            .find(|c| c.text == text)
            .expect("a cell with the text");
        (
            open.rect.x + EDGE + cell.rect.x + cell.rect.width / 2.,
            open.rect.y + EDGE + cell.rect.y + cell.rect.height / 2.,
        )
    }

    #[test]
    fn days_count_from_the_epoch_and_back() {
        assert_eq!(Ymd::new(1970, 1, 1).days(), 0);
        assert_eq!(Ymd::new(1970, 1, 1).weekday(), 4);
        assert_eq!(Ymd::new(2020, 2, 29).weekday(), 6);
        let leap_day = Ymd::from_days(Ymd::new(2020, 3, 1).days() - 1);
        assert_eq!(leap_day, Ymd::new(2020, 2, 29));
        assert_eq!(Ymd::new(2020, 1, 31).plus_months(1), Ymd::new(2020, 2, 29));
        assert_eq!(Ymd::new(2020, 12, 15).plus_months(1), Ymd::new(2021, 1, 15));
        assert_eq!(Ymd::parse("2021-02-29"), None);
    }

    #[test]
    fn a_click_on_a_day_chooses_it_and_a_month_button_turns_the_month() {
        let mut open = date("2020-03-04", DateKind::Date);
        let (x, y) = center(&open, "\u{203a}");
        assert_eq!(open.press(x, y), Outcome::Keep);
        let (x, y) = center(&open, "20");
        assert_eq!(open.press(x, y), Outcome::Pick("2020-04-20".into()));
        assert_eq!(
            open.press(0., 500.),
            Outcome::Close,
            "off the pop-up closes it"
        );
    }

    #[test]
    fn a_datetime_local_keeps_its_time_and_the_keys_walk_the_days() {
        let mut open = date("2020-03-04T13:05", DateKind::DateTimeLocal);
        assert_eq!(open.key("ArrowDown"), Outcome::Keep);
        assert_eq!(open.key("PageDown"), Outcome::Keep);
        assert_eq!(open.key("Enter"), Outcome::Pick("2020-04-11T13:05".into()));
        let mut empty = date("", DateKind::DateTimeLocal);
        let today_at_midnight = Outcome::Pick("2021-06-15T00:00".into());
        assert_eq!(empty.key("Enter"), today_at_midnight, "starts at today");
        assert_eq!(empty.key("Escape"), Outcome::Close);
    }

    #[test]
    fn a_time_of_day_with_seconds_is_kept_by_a_day_and_listed_in_the_time_list() {
        // What `new Date().toISOString().slice(0, 19)` writes.
        let mut open = date("2020-03-04T13:05:30", DateKind::DateTimeLocal);
        open.key("ArrowDown");
        assert_eq!(
            open.key("Enter"),
            Outcome::Pick("2020-03-11T13:05:30".into())
        );
        let mut open = date("2020-03-04T13:05:30.125", DateKind::DateTimeLocal);
        assert_eq!(
            open.key("Enter"),
            Outcome::Pick("2020-03-04T13:05:30.125".into())
        );
        let mut times = self::open(Opening::Time("13:05:30".into()));
        assert_eq!(times.key("Enter"), Outcome::Pick("13:05:30".into()));
        assert!(times.cells().iter().any(|c| c.text == "1:05:30 PM"));
        assert!(!is_clock("13:05:61") && !is_clock("1305") && !is_clock("13:05:30."));
    }

    #[test]
    fn the_time_list_picks_the_row_and_lists_a_value_between_the_halves() {
        let mut open = open(Opening::Time("13:05".into()));
        assert_eq!(open.key("Enter"), Outcome::Pick("13:05".into()));
        // The list scrolled to show 13:05, the last of eight rows, so 13:30 is not drawn yet.
        let (x, y) = center(&open, "1:00 PM");
        open.hover(x, y);
        assert_eq!(open.key("Enter"), Outcome::Pick("13:00".into()));
        assert_eq!(open.key("End"), Outcome::Keep);
        assert_eq!(open.key("Enter"), Outcome::Pick("23:30".into()));
        assert_eq!(open.rect.height, MOST_ROWS as f32 * ROW + 2.);
    }

    #[test]
    fn the_colour_grid_and_the_hex_row_choose_a_colour() {
        let mut open = open(Opening::Color([0, 0, 0]));
        assert_eq!(open.key("Enter"), Outcome::Pick("#000000".into()));
        for key in ["F", "f", "8", "0", "0"] {
            assert_eq!(open.key(key), Outcome::Keep);
        }
        assert_eq!(
            open.key("Enter"),
            Outcome::Keep,
            "five digits are not a colour"
        );
        open.key("0");
        assert_eq!(open.key("Enter"), Outcome::Pick("#ff8000".into()));
        let (x, y) = (
            open.rect.x + EDGE + 5. + SWATCH + 1.,
            open.rect.y + EDGE + 6.,
        );
        assert_eq!(
            open.press(x, y),
            Outcome::Pick("#242424".into()),
            "the second grey"
        );
    }

    #[test]
    fn a_pop_up_opens_over_the_input_when_there_is_no_room_under_it() {
        let low = Rect::new(10., 580., 116., 21.);
        let opening = Opening::Date(DateKind::Date, String::new());
        let open = Picker::open(7, &opening, low, WINDOW, TODAY);
        assert!(open.rect.y + open.rect.height <= low.y);
    }
}
