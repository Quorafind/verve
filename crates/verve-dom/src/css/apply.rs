//! Declaration application for the cascade: logical-to-physical mapping, `all` reset shorthand,
//! and `revert` / `revert-layer` history rollback.

use std::collections::{HashMap, HashSet};

use super::cascade::{Precedence, Rank};
use super::layer::{History, Place};
use super::logical::{LOGICAL, WritingMode, is_pair, maybe_logical, physical};
use super::media::Environment;
use super::sheet::{Declaration, RegisteredProperty};
use super::shorthand::{expansion, longhands, note_var, pending};
use super::style::Style;
use super::values::{CssKeyword, css_keyword, is_inherited, set_declared};
use super::variables::{MAX_VARIABLE_BYTES, StyleLookup, resolve_custom_into, substitute_env};
use crate::cssom::shorthand::FONT_RESET_ONLY;
use crate::fxhash::FxHashMap;

/// Whether a declaration's value is the keyword `revert` or `revert-layer`.
pub(super) fn says_revert(declaration: &Declaration) -> bool {
    let trimmed = declaration.value.trim();
    trimmed.eq_ignore_ascii_case("revert") || trimmed.eq_ignore_ascii_case("revert-layer")
}

/// Sets `style` by `matched`, lowest rank first. With `revert`, what each longhand was is kept
/// so that `revert` and `revert-layer` can roll it back.
pub(super) fn apply(
    style: &mut Style,
    matched: &[(Rank, &Declaration)],
    inherited: &Style,
    revert: bool,
    resolved_axes: Option<(bool, WritingMode)>,
) -> Option<(bool, WritingMode)> {
    let last_revert_idx = if revert {
        matched.iter().rposition(|(_, d)| says_revert(d))
    } else {
        None
    };
    let mut history = History::default();
    // Logical properties are swapped for the physical ones the element's own `direction` and
    // `writing-mode` make of them, so both are settled first over every declaration.
    let logical_axes = resolved_axes.or_else(|| {
        matched
            .iter()
            .any(|(_, d)| maybe_logical(&d.name))
            .then(|| (is_rtl(style, matched), writing_mode_of(style, matched)))
    });
    // `direction: revert` is what the user agent's sheet said (`dir=rtl` is one of its rules),
    // and the inherited direction when it said nothing.
    let mut ua_direction: Option<&str> = None;
    for (idx, &(rank, declaration)) in matched.iter().enumerate() {
        let active_revert = last_revert_idx.is_some_and(|last| idx <= last);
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
                    apply_one(
                        style,
                        &mut history,
                        rank,
                        name,
                        value,
                        inherited,
                        active_revert,
                    );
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
                        // The space keeps a `var(` at the start of the text a word of its own.
                        format!("{}{} {}", u8::from(rtl), wm.code(), text),
                    );
                }
            }
            None => {
                let name = &declaration.name;
                let value = text;
                apply_one(
                    style,
                    &mut history,
                    rank,
                    name,
                    value,
                    inherited,
                    active_revert,
                );
                if matches!(
                    name.as_str(),
                    "white-space-collapse" | "text-wrap-mode" | "white-space-trim"
                ) {
                    sync_white_space_shorthand(style);
                }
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
    logical_axes
}

pub(super) fn computed_axes(style: &Style) -> (bool, WritingMode) {
    let rtl = style
        .get("direction")
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("rtl"));
    let mode = style
        .get("writing-mode")
        .map_or(WritingMode::HorizontalTb, |value| WritingMode::parse(value));
    (rtl, mode)
}

/// Keeps `style["white-space"]` synchronized when `white-space-collapse` / `text-wrap-mode` /
/// `white-space-trim` are declared directly (e.g. expanded from CSSOM `style.whiteSpace`) so
/// layout and `innerText` always observe the effective `white-space` mode.
fn sync_white_space_shorthand(style: &mut Style) {
    let collapse = style
        .get("white-space-collapse")
        .map_or("collapse", String::as_str);
    let wrap = style.get("text-wrap-mode").map_or("wrap", String::as_str);
    let trim = style.get("white-space-trim").map_or("none", String::as_str);
    let mut parts = Vec::new();
    if collapse != "collapse" {
        parts.push(collapse);
    }
    if wrap != "wrap" {
        parts.push(wrap);
    }
    if trim != "none" {
        parts.push(trim);
    }
    let raw = if parts.is_empty() {
        "collapse wrap".to_owned()
    } else {
        parts.join(" ")
    };
    if let Some(canon) = super::serialize::specified("white-space", &raw) {
        style.insert("white-space".to_owned(), canon);
    }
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
                Some(WritingMode::parse(trimmed))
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
            let saved = history.revert(&longhand, rank.place(), by_origin);
            restore(style, longhand, saved, inherited, Some(name));
        }
        return;
    }
    let before = style.clone();
    set_declared(style, name, value, inherited);
    record_diff(&before, style, history, rank.place());
}

fn restore(
    style: &mut Style,
    key: String,
    (value, inherits): (Option<&str>, bool),
    inherited: &Style,
    shorthand: Option<&str>,
) {
    if inherits {
        style.mark_explicit_inherit(&key);
    } else {
        style.clear_explicit_inherit(&key);
    }
    if let Some(value) = value {
        style.insert(key, value.to_owned());
    } else if inherits || (shorthand == Some(key.as_str()) && expansion(&key).is_some()) {
        style.remove(&key);
    } else {
        set_declared(style, &key, "unset", inherited);
    }
}

fn record_diff(before: &Style, after: &Style, history: &mut History, place: Place) {
    for (key, now) in after.iter() {
        if before.get(key) != Some(now) {
            history.record(key, place, Some(now), after.is_explicit_inherit(key));
        }
    }
    for (key, _) in before.iter() {
        if !after.contains_key(key) {
            history.record(key, place, None, after.is_explicit_inherit(key));
        }
    }
    // 同值覆盖也会改变依赖，父元素尚无该属性时两边甚至都没有值。
    for key in before
        .explicit_inherit_names()
        .chain(after.explicit_inherit_names())
    {
        let inherits = after.is_explicit_inherit(key);
        if before.is_explicit_inherit(key) != inherits && before.get(key) == after.get(key) {
            history.record(key, place, after.get(key).map(String::as_str), inherits);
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
            style.clear_all_explicit_inherits();
            style.retain_plain(|k| keep(k));
            style.insert("display".to_owned(), "inline".to_owned());
        }
        CssKeyword::Unset => {
            style.clear_all_explicit_inherits();
            style.retain_plain(|k| keep(k));
            for (k, v) in inherited.inherited_iter() {
                if !keep(k) && !k.starts_with('\u{0}') {
                    style.insert(k.clone(), v.clone());
                }
            }
            style.insert("display".to_owned(), "inline".to_owned());
        }
        CssKeyword::Inherit => {
            style.clear_all_explicit_inherits();
            style.mark_explicit_inherit("*");
            style.retain_plain(|k| keep(k));
            for (k, v) in inherited.plain_iter() {
                if !keep(k) && !k.starts_with('\u{0}') {
                    style.insert(k.clone(), v.clone());
                }
            }
        }
        CssKeyword::Revert | CssKeyword::RevertLayer => {
            let mut keys: HashSet<String> = style
                .plain_iter()
                .map(|(k, _)| k)
                .filter(|k| !keep(k) && !k.starts_with('\u{0}'))
                .cloned()
                .collect();
            for k in history.properties() {
                if k != "*" && !keep(&k) && !k.starts_with('\u{0}') && !k.starts_with("--") {
                    keys.insert(k);
                }
            }
            keys.insert("display".to_owned());
            style.retain_plain(|k| keep(k));
            // A shorthand with nothing to go back to resets its longhands, so it goes before
            // them, the wider one first (`border`, `border-top`, `border-top-width`).
            let mut keys: Vec<(usize, String)> = keys
                .into_iter()
                .map(|key| (longhands(&key).len(), key))
                .collect();
            keys.sort_unstable_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
            let by_origin = keyword == CssKeyword::Revert;
            style.clear_all_explicit_inherits();
            if history.revert("*", rank.place(), by_origin).1 {
                style.mark_explicit_inherit("*");
            }
            for (_, key) in keys {
                let saved = history.revert(&key, rank.place(), by_origin);
                restore(style, key, saved, inherited, None);
            }
            // The shorthand layout reads says what its longhands went back to.
            sync_white_space_shorthand(style);
            return;
        }
    }
    if let Some(before) = before {
        record_diff(&before, style, history, rank.place());
    }
}

/// The custom properties of `style` with a `var()` in them, taken out of it: the ones the node
/// declares, since what it inherits is resolved already.
fn take_own_customs(style: &mut Style) -> HashMap<String, String> {
    // 注册属性常有相同的字面初值。筛完再复制，保留原始 touched 供后续阶段读取。
    let mut varied: Vec<String> = style
        .touched()
        .iter()
        .filter(|name| {
            style
                .get(name)
                .is_some_and(|value| value.contains("var(") || value.contains("if("))
        })
        .cloned()
        .collect();
    varied.sort_unstable();
    varied.dedup();
    varied
        .into_iter()
        .filter_map(|name| style.remove(&name).map(|value| (name, value)))
        .collect()
}

/// Whether `property`, once a `var()` in it is read, may be several words of a shorthand's,
/// which can be told apart only then.
fn is_reopened_shorthand(property: &str) -> bool {
    matches!(
        property,
        "transition"
            | "animation"
            | "background"
            | "mask"
            | "list-style"
            | "margin"
            | "padding"
            | "inset"
            | "border"
            | "border-top"
            | "border-right"
            | "border-bottom"
            | "border-left"
            | "border-width"
            | "border-style"
            | "border-color"
            | "border-radius"
            | "outline"
            | "grid-template"
            | "grid-row"
            | "grid-column"
            | "grid-area"
            | "white-space"
            | "text-wrap"
            | "text-decoration"
            | "font"
            | "font-variant"
            | "font-synthesis"
            | "animation-range"
            | "contain-intrinsic-size"
    )
}

/// `var()` resolved against what `style` holds, custom properties included; a value that
/// cannot be falls back to what it inherits, if it is inherited. Answers the properties whose
/// value came to a CSS-wide keyword, which only the cascade can say the meaning of. `takes`
/// says whether a property takes a value: one it does not is as good as one that cannot be
/// substituted (CSS Variables 1 §3.1, "invalid at computed-value time").
pub(super) fn resolve_variables(
    style: &mut Style,
    inherited: &Style,
    properties: &FxHashMap<String, RegisteredProperty>,
    env: &Environment,
    takes: &mut dyn FnMut(&str, &str) -> bool,
) -> Vec<(String, CssKeyword)> {
    // What a node inherits is resolved already (no `var()` left in a custom property): a custom
    // property is substituted on the node that declares it, and its children take that value.
    // So only the custom properties with a `var()` in them are the node's own to work out, among
    // themselves (a cycle makes them invalid) and against the rest, which are as they are. The
    // other properties then read `style` itself.
    let own = take_own_customs(style);
    if !own.is_empty() {
        resolve_custom_into(&own, style, inherited, properties, env);
    }
    let mut keywords: Vec<(String, CssKeyword)> = own
        .keys()
        .filter_map(|name| css_keyword(style.get(name)?).map(|keyword| (name.clone(), keyword)))
        .collect();
    let resolutions = variable_resolutions(style, inherited, properties, env);
    let mut reopen = Vec::new();
    for (key, resolved, varied) in resolutions {
        let resolved = resolved.filter(|value| !varied || takes(&key, value));
        match resolved {
            Some(value) => {
                keywords.extend(css_keyword(&value).map(|keyword| (key.clone(), keyword)));
                // What a `var()` stood for may be several words of a shorthand's, which can be
                // told apart only now.
                if varied && is_reopened_shorthand(&key) {
                    reopen.push((key.clone(), value.clone()));
                }
                style.insert(key, value);
            }
            None => {
                style.remove(&key);
                if !key.starts_with("--")
                    && is_inherited(&key)
                    && let Some(value) = inherited.get(&key)
                {
                    style.insert(key.clone(), value.clone());
                }
                if varied && is_reopened_shorthand(&key) {
                    for lh in longhands(&key) {
                        if lh == key {
                            continue;
                        }
                        let marked = style
                            .get(&pending(&lh))
                            .is_some_and(|owner| owner.is_empty() || *owner == key);
                        if marked {
                            style.remove(&lh);
                            if is_inherited(&lh)
                                && let Some(v) = inherited.get(&lh)
                            {
                                style.insert(lh, v.clone());
                            }
                        }
                    }
                }
            }
        }
    }
    for (key, value) in reopen {
        if let Some(expand) = expansion(&key) {
            // Only the longhands nothing declared after the shorthand take what it comes to.
            let mut opened = Style::new();
            expand(&mut opened, &key, &value);
            // A longhand is the shorthand's to set when it marked it last.
            let is_marked = |style: &Style, longhand: &str| {
                style
                    .get(&pending(longhand))
                    .is_some_and(|owner| owner.is_empty() || *owner == key)
            };
            if key == "font" {
                for (longhand, _) in FONT_RESET_ONLY {
                    if is_marked(style, longhand) {
                        style.remove(longhand);
                    }
                }
            }
            for (longhand, text) in opened {
                if longhand == key || is_marked(style, &longhand) {
                    style.insert(longhand, text);
                }
            }
        }
    }
    map_waiting_logical(style);
    style.retain_own(|k| !k.starts_with('\u{0}'));
    keywords
}

/// `matched` with the declaration that gave each of `keywords` its value saying the keyword
/// itself: what a `var()` or `if()` that comes to one means (CSS Values 5 §9.4). `None` when no
/// declaration of `matched` gave one.
pub(super) fn with_keywords(
    matched: &[(Rank, &Declaration)],
    keywords: &[(String, CssKeyword)],
) -> Option<Vec<(Rank, Declaration)>> {
    // A keyword read through a custom property was that property's own to say first.
    let reads = |name: &str| {
        let mut own = matched.iter().filter(|(_, d)| d.name == name);
        own.next_back().is_some_and(|(_, d)| {
            keywords.iter().any(|(other, _)| {
                other != name && other.starts_with("--") && d.value.contains(other.as_str())
            })
        })
    };
    if keywords.iter().all(|(name, _)| reads(name)) {
        return None;
    }
    let mut found = false;
    let mut said: Vec<(Rank, Declaration)> = matched
        .iter()
        .map(|(rank, declaration)| (*rank, (*declaration).clone()))
        .collect();
    for (name, keyword) in keywords.iter().filter(|(name, _)| !reads(name)) {
        let substituted = |value: &str| value.contains("var(") || value.contains("if(");
        if let Some((_, declaration)) = said
            .iter_mut()
            .rfind(|(_, d)| d.name == *name && substituted(&d.value))
        {
            keyword.text().clone_into(&mut declaration.value);
            found = true;
        }
    }
    found.then_some(said)
}

/// The logical shorthands with a `var()` in them, mapped now that the `var()` is read: their two
/// values, or none (invalid at computed-value time, so what they set is unset).
fn map_waiting_logical(style: &mut Style) {
    let waiting: Vec<(String, String)> = style
        .own()
        .iter()
        .filter(|(key, _)| key.starts_with(LOGICAL))
        .map(|(key, text)| (key[LOGICAL.len()..].to_owned(), text.clone()))
        .collect();
    for (name, text) in waiting {
        let mut chars = text.chars();
        let rtl = chars.next() == Some('1');
        let wm = chars
            .next()
            .map_or(WritingMode::HorizontalTb, WritingMode::from_code);
        let value = chars.as_str().trim_start();
        let names = physical(&name, "", rtl, wm).unwrap_or_default();
        let values = physical(&name, value, rtl, wm).unwrap_or_default();
        for (at, (edge, _)) in names.iter().enumerate() {
            if !style.contains_key(&pending(edge)) {
                continue;
            }
            match values.get(at) {
                Some((_, text)) => style.insert(edge.clone(), text.clone()),
                None => style.remove(edge),
            };
        }
    }
}

fn variable_resolutions(
    style: &Style,
    inherited: &Style,
    properties: &FxHashMap<String, RegisteredProperty>,
    env: &Environment,
) -> Vec<(String, Option<String>, bool)> {
    // Only the node's own custom properties can be too long to be substituted: they are dropped,
    // as they are when resolved.
    let too_long = style.touched().iter().filter(|name| {
        style
            .get(name)
            .is_some_and(|value| value.len() > MAX_VARIABLE_BYTES)
    });
    let mut resolutions: Vec<(String, Option<String>, bool)> =
        too_long.map(|name| (name.clone(), None, false)).collect();
    let substituted = |value: &str| value.contains("var(") || value.contains("if(");
    let mut lookup = StyleLookup {
        style: Some(style),
        inherited: Some(inherited),
        properties: Some(properties),
    };
    if style.shares_inherited_with(inherited) {
        resolutions.extend(
            style
                .own()
                .iter()
                .filter(|(_, value)| substituted(value))
                .map(|(key, value)| {
                    (
                        key.clone(),
                        substitute_env(value, &mut lookup, env, 0),
                        true,
                    )
                }),
        );
    } else {
        resolutions.extend(
            style
                .plain_iter()
                .filter(|(_, value)| substituted(value))
                .map(|(key, value)| {
                    (
                        key.clone(),
                        substitute_env(value, &mut lookup, env, 0),
                        true,
                    )
                }),
        );
    }
    resolutions
}
