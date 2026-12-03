//! Declaration application for the cascade: logical-to-physical mapping, `font` shorthand
//! deferral, `all` reset shorthand, and `revert` / `revert-layer` history rollback.

use std::collections::HashSet;

use super::cascade::{Precedence, Rank};
use super::layer::{History, Place};
use super::logical::{LOGICAL, WritingMode, is_pair, maybe_logical, physical};
use super::sheet::Declaration;
use super::shorthand::{expansion, longhands, note_var};
use super::style::Style;
use super::values::{
    CssKeyword, FONT_LONGHANDS, css_keyword, font_longhands, is_inherited, set_declared,
};

/// Whether a declaration's value is the keyword `revert` or `revert-layer`.
pub(super) fn says_revert(declaration: &Declaration) -> bool {
    let trimmed = declaration.value.trim();
    trimmed.eq_ignore_ascii_case("revert") || trimmed.eq_ignore_ascii_case("revert-layer")
}

/// The `font` shorthand is opened up once its `var()`s are resolved: the longhands a node
/// declares after its own `font` win over it, as later declarations do.
#[derive(Default)]
pub(super) struct Font<'a> {
    own: bool,
    overridden: Vec<&'a str>,
}

impl<'a> Font<'a> {
    fn note(&mut self, property: &'a str, value: &str) {
        if property == "all" && css_keyword(value).is_some() {
            self.own = false;
            self.overridden.clear();
        } else if property == "font" {
            self.own = true;
            self.overridden.clear();
        } else if self.own && FONT_LONGHANDS.contains(&property) {
            self.overridden.push(property);
        }
    }

    pub(super) fn open(&self, style: &mut Style) {
        if !self.own {
            return;
        }
        if let Some(longhands) = style.get("font").and_then(|font| font_longhands(font)) {
            for (name, value) in longhands {
                if !self.overridden.contains(&name) {
                    style.insert(name.to_owned(), value);
                }
            }
        }
    }
}

/// Sets `style` by `matched`, lowest rank first. With `revert`, what each longhand was is kept
/// so that `revert` and `revert-layer` can roll it back.
pub(super) fn apply<'a>(
    style: &mut Style,
    matched: Vec<(Rank, &'a Declaration)>,
    inherited: &Style,
    revert: bool,
    hidden: bool,
) -> Font<'a> {
    let mut font = Font::default();
    let mut history = History::default();
    if revert && hidden {
        history.record("display", (Precedence::UserAgent, 0), Some("none"));
    }
    // Logical properties are swapped for the physical ones the element's own `direction` and
    // `writing-mode` make of them, so both are settled first over every declaration.
    let logical_axes = matched
        .iter()
        .any(|(_, d)| maybe_logical(&d.name))
        .then(|| (is_rtl(style, &matched), writing_mode_of(style, &matched)));
    // `direction: revert` is what the user agent's sheet said (`dir=rtl` is one of its rules),
    // and the inherited direction when it said nothing.
    let mut ua_direction: Option<&str> = None;
    for (rank, declaration) in matched {
        font.note(&declaration.name, &declaration.value);
        let mut text = declaration.value.as_str();
        if declaration.name == "direction" {
            if rank.precedence == Precedence::UserAgent {
                ua_direction = Some(text);
            } else if text.trim().eq_ignore_ascii_case("revert") {
                text = ua_direction.unwrap_or("inherit");
            }
        }
        let mapped = logical_axes.and_then(|(rtl, wm)| physical(&declaration.name, text, rtl, wm));
        match mapped {
            Some(declared) => {
                for (name, value) in &declared {
                    apply_one(style, &mut history, rank, name, value, inherited, revert);
                }
                // The two values of `margin-inline: var(--m)` are told apart once `--m` is
                // known: until then each edge holds the whole text, marked, and the
                // declaration is kept to be mapped again (see `resolve_variables`).
                if text.contains("var(") && is_pair(&declaration.name) {
                    for (name, _) in &declared {
                        note_var(style, name, true);
                    }
                    let (rtl, wm) = logical_axes.unwrap_or((false, WritingMode::HorizontalTb));
                    style.insert(
                        format!("{LOGICAL}{}", declaration.name),
                        format!("{}{}{}", u8::from(rtl), wm.code(), text),
                    );
                }
            }
            None => {
                let name = &declaration.name;
                let value = text;
                apply_one(style, &mut history, rank, name, value, inherited, revert);
            }
        }
    }
    // Keywords are not case sensitive, and what reads `direction` compares it as `rtl`.
    if let Some(direction) = style.get_mut("direction")
        && !direction.contains("var(")
        && direction.bytes().any(|b| b.is_ascii_uppercase())
    {
        direction.make_ascii_lowercase();
    }
    font
}

/// Whether the element ends up with `direction: rtl`: the last declaration of it that says a
/// direction, or what it inherited. (A `var()` there is not known yet, and leaves it as it was.)
fn is_rtl(style: &Style, matched: &[(Rank, &Declaration)]) -> bool {
    let mut rtl = style
        .get("direction")
        .is_some_and(|d| d.trim().eq_ignore_ascii_case("rtl"));
    let inherited = rtl;
    // What the user agent's sheet said, which `revert` goes back to.
    let mut user_agent = None;
    for (rank, declaration) in matched {
        if declaration.name == "direction" {
            let trimmed = declaration.value.trim();
            let now = if trimmed.eq_ignore_ascii_case("rtl") {
                Some(true)
            } else if trimmed.eq_ignore_ascii_case("ltr")
                || trimmed.eq_ignore_ascii_case("initial")
                || trimmed.eq_ignore_ascii_case("revert-layer")
            {
                Some(false)
            } else if trimmed.eq_ignore_ascii_case("inherit")
                || trimmed.eq_ignore_ascii_case("unset")
            {
                Some(inherited)
            } else if trimmed.eq_ignore_ascii_case("revert") {
                Some(user_agent.unwrap_or(inherited))
            } else {
                None
            };
            if rank.precedence == Precedence::UserAgent {
                user_agent = now;
            }
            rtl = now.unwrap_or(rtl);
        }
    }
    rtl
}

fn writing_mode_of(style: &Style, matched: &[(Rank, &Declaration)]) -> WritingMode {
    let mut wm = style
        .get("writing-mode")
        .map_or(WritingMode::HorizontalTb, |w| WritingMode::parse(w));
    let inherited = wm;
    let mut user_agent = None;
    for (rank, declaration) in matched {
        if declaration.name == "writing-mode" {
            let trimmed = declaration.value.trim();
            let now = if trimmed.eq_ignore_ascii_case("initial")
                || trimmed.eq_ignore_ascii_case("revert-layer")
                || trimmed.eq_ignore_ascii_case("horizontal-tb")
            {
                Some(WritingMode::HorizontalTb)
            } else if trimmed.eq_ignore_ascii_case("vertical-rl")
                || trimmed.eq_ignore_ascii_case("sideways-rl")
            {
                Some(WritingMode::VerticalRl)
            } else if trimmed.eq_ignore_ascii_case("vertical-lr")
                || trimmed.eq_ignore_ascii_case("sideways-lr")
            {
                Some(WritingMode::VerticalLr)
            } else if trimmed.eq_ignore_ascii_case("inherit")
                || trimmed.eq_ignore_ascii_case("unset")
            {
                Some(inherited)
            } else if trimmed.eq_ignore_ascii_case("revert") {
                Some(user_agent.unwrap_or(inherited))
            } else {
                None
            };
            if rank.precedence == Precedence::UserAgent {
                user_agent = now;
            }
            wm = now.unwrap_or(wm);
        }
    }
    wm
}

/// Applies one declaration, noting what it changed for `revert` / `revert-layer` when present.
fn apply_one(
    style: &mut Style,
    history: &mut History,
    rank: Rank,
    name: &str,
    value: &str,
    inherited: &Style,
    revert: bool,
) {
    if name == "all" {
        apply_all(style, history, rank, value, inherited, revert);
        return;
    }
    if !revert {
        set_declared(style, name, value, inherited);
        return;
    }
    let keyword = css_keyword(value);
    if matches!(keyword, Some(CssKeyword::Revert | CssKeyword::RevertLayer)) {
        let by_origin = keyword == Some(CssKeyword::Revert);
        for longhand in longhands(name) {
            let prev = if by_origin {
                history
                    .revert_origin(&longhand, rank.precedence.origin())
                    .map(str::to_owned)
            } else {
                history.revert(&longhand, rank.place()).map(str::to_owned)
            };
            match prev {
                Some(before) => {
                    style.insert(longhand, before);
                }
                None if longhand == name && expansion(name).is_some() => {
                    style.remove(&longhand);
                }
                None => {
                    set_declared(style, &longhand, "unset", inherited);
                }
            }
        }
        return;
    }
    let before = style.clone();
    set_declared(style, name, value, inherited);
    record_diff(&before, style, history, rank.place());
}

fn record_diff(before: &Style, after: &Style, history: &mut History, place: Place) {
    for (key, now) in after.iter() {
        if before.get(key) != Some(now) {
            history.record(key, place, Some(now));
        }
    }
    for (key, _) in before.iter() {
        if !after.contains_key(key) {
            history.record(key, place, None);
        }
    }
}

fn apply_all(
    style: &mut Style,
    history: &mut History,
    rank: Rank,
    value: &str,
    inherited: &Style,
    revert: bool,
) {
    let Some(keyword) = css_keyword(value) else {
        return;
    };
    let keep = |key: &str| matches!(key, "direction" | "unicode-bidi");
    let before = revert.then(|| style.clone());
    match keyword {
        CssKeyword::Initial => {
            style.retain_plain(|k| keep(k));
            style.insert("display".to_owned(), "inline".to_owned());
        }
        CssKeyword::Unset => {
            style.retain_plain(|k| keep(k));
            for (k, v) in inherited.plain() {
                if !keep(k) && !k.starts_with('\u{0}') && is_inherited(k) {
                    style.insert(k.clone(), v.clone());
                }
            }
            style.insert("display".to_owned(), "inline".to_owned());
        }
        CssKeyword::Inherit => {
            style.retain_plain(|k| keep(k));
            for (k, v) in inherited.plain() {
                if !keep(k) && !k.starts_with('\u{0}') {
                    style.insert(k.clone(), v.clone());
                }
            }
        }
        CssKeyword::Revert | CssKeyword::RevertLayer => {
            let mut keys: HashSet<String> = style
                .plain()
                .keys()
                .filter(|k| !keep(k) && !k.starts_with('\u{0}'))
                .cloned()
                .collect();
            for k in history.properties() {
                if !keep(&k) && !k.starts_with('\u{0}') && !k.starts_with("--") {
                    keys.insert(k);
                }
            }
            keys.insert("display".to_owned());
            style.retain_plain(|k| keep(k));
            let by_origin = keyword == CssKeyword::Revert;
            for key in keys {
                let prev = if by_origin {
                    history
                        .revert_origin(&key, rank.precedence.origin())
                        .map(str::to_owned)
                } else {
                    history.revert(&key, rank.place()).map(str::to_owned)
                };
                match prev {
                    Some(v) => {
                        style.insert(key, v);
                    }
                    None => set_declared(style, &key, "unset", inherited),
                }
            }
            return;
        }
    }
    if let Some(before) = before {
        record_diff(&before, style, history, rank.place());
    }
}
