//! `<link>` elements: stylesheets that join the cascade once fetched, and the icons a page
//! names. A sheet the parser meets in `<head>` (and whose `media` is the screen's) holds back
//! scripts and the first paint; one the page adds, or one in `<body>`, only holds back `load`.

use boa_engine::Context;
use url::Url;

use super::{Destination, Document, LoadResult, Wait, net};
use crate::charset::read_style_sheet;
use crate::css::{ImportScope, MediaQuery, Sheet, imports};
use crate::dom::NodeId;
use crate::state::{SheetOwner, SheetRecord, State, shared};

/// Resolved loading intent of a `<link>` element.
enum LinkIntent {
    None,
    Stylesheet { url: Url, blocking: bool },
    PreloadStyle(Url),
    ModulePreload(Url),
}

fn rel_tokens(state: &State, node: NodeId) -> Vec<String> {
    state
        .dom
        .get_attr(node, "rel")
        .unwrap_or_default()
        .to_ascii_lowercase()
        .split_whitespace()
        .map(str::to_owned)
        .collect()
}

fn link_url(state: &State, node: NodeId) -> Option<Url> {
    let href = state.dom.get_attr(node, "href").unwrap_or_default();
    let trimmed = href.trim_ascii();
    if trimmed.is_empty() {
        return None;
    }
    state.parse_url_for(node, trimmed).ok()
}

/// Whether `node` is currently a connected, enabled `<link rel="stylesheet">` whose `media`
/// query matches the document's environment and should participate in the cascade.
fn link_is_active(state: &State, node: NodeId) -> bool {
    if !state.dom.is_connected(node) || state.dom.get(node).and_then(|n| n.tag()) != Some("link") {
        return false;
    }
    let tokens = rel_tokens(state, node);
    if !tokens.iter().any(|t| t == "stylesheet") || tokens.iter().any(|t| t == "alternate") {
        return false;
    }
    if state.dom.get_attr(node, "disabled").is_some() {
        return false;
    }
    let media = state.dom.get_attr(node, "media").unwrap_or_default();
    MediaQuery::new(&media).matches(&state.env)
}

fn classify_link(state: &State, node: NodeId) -> LinkIntent {
    let tokens = rel_tokens(state, node);
    let Some(url) = link_url(state, node) else {
        return LinkIntent::None;
    };
    if tokens.iter().any(|t| t == "modulepreload") {
        return LinkIntent::ModulePreload(url);
    }
    if tokens.iter().any(|t| t == "stylesheet") && !tokens.iter().any(|t| t == "alternate") {
        let media = state.dom.get_attr(node, "media").unwrap_or_default();
        let blocking = blocks(state, node)
            && state.dom.get_attr(node, "disabled").is_none()
            && MediaQuery::new(&media).matches(&state.env);
        return LinkIntent::Stylesheet { url, blocking };
    }
    if tokens.iter().any(|t| t == "preload") {
        let dest = state.dom.get_attr(node, "as").unwrap_or_default();
        if dest.trim_ascii().eq_ignore_ascii_case("style") {
            return LinkIntent::PreloadStyle(url);
        }
    }
    LinkIntent::None
}

/// A `<link>` joined the document: a stylesheet, style preload, or modulepreload is asked for,
/// and any icon or `preconnect`/`dns-prefetch` hint is noted.
pub(super) fn discover(context: &mut Context, node: NodeId) {
    let (wanted, preconnect) = {
        let state = shared(context);
        let mut state = state.borrow_mut();
        let tokens = rel_tokens(&state, node);
        if tokens.iter().any(|t| t.ends_with("icon"))
            && let Some(url) = link_url(&state, node)
        {
            state.load.icons.push(url.to_string());
        }
        let is_preconnect = tokens.iter().any(|t| t == "preconnect");
        let is_dns_prefetch = tokens.iter().any(|t| t == "dns-prefetch");
        let preconnect = (is_preconnect || is_dns_prefetch)
            .then(|| link_url(&state, node).map(|url| (url, is_preconnect)))
            .flatten();
        let wanted = match classify_link(&state, node) {
            LinkIntent::ModulePreload(url) => {
                let key = format!("modulepreload:{url}");
                if state.load.linked.get(&node).map(String::as_str) != Some(key.as_str()) {
                    state.load.linked.insert(node, key);
                    state.load.module_preloads.push((node, url));
                }
                None
            }
            LinkIntent::Stylesheet { url, blocking } => {
                let key = url.to_string();
                if state.load.linked.get(&node).map(String::as_str) == Some(key.as_str()) {
                    sync_link_sheet(&mut state, node, false);
                    None
                } else {
                    state.load.linked.insert(node, key.clone());
                    state.load.blocking_sheets += usize::from(blocking);
                    Some((url, blocking, true, key))
                }
            }
            LinkIntent::PreloadStyle(url) => {
                let key = url.to_string();
                if state.load.linked.get(&node).map(String::as_str) == Some(key.as_str()) {
                    None
                } else {
                    state.load.linked.insert(node, key.clone());
                    Some((url, false, false, key))
                }
            }
            LinkIntent::None => None,
        };
        (wanted, preconnect)
    };
    if let Some((url, with_tls)) = preconnect {
        super::preload::hint_preconnect(context, &url, with_tls);
    }
    if let Some((url, blocking, blocks_load, key)) = wanted {
        net::start(
            context,
            url,
            Destination::Style,
            Wait::Sheet {
                node,
                blocking,
                blocks_load,
                url: key,
            },
        );
    }
}

/// Handles mutations of `<link>` attributes (`href`, `rel`, `media`, `disabled`, `as`) after the
/// element is connected, supporting async CSS patterns such as
/// `media="print" onload="this.media='all'"`, `rel="preload" as="style" onload="this.rel='stylesheet'"`,
/// dynamic `link.disabled` toggles, and late-assigned `link.href`.
pub(super) fn attribute_changed(context: &mut Context, node: NodeId, name: &str) {
    let should_discover = {
        let state = shared(context);
        let mut state = state.borrow_mut();
        if !state.load.active
            || !state.dom.is_connected(node)
            || state.dom.get(node).and_then(|n| n.tag()) != Some("link")
        {
            return;
        }
        match name {
            "media" | "disabled" => {
                sync_link_sheet(&mut state, node, false);
                false
            }
            "href" | "rel" | "as" => {
                let current_key = match classify_link(&state, node) {
                    LinkIntent::Stylesheet { ref url, .. } | LinkIntent::PreloadStyle(ref url) => {
                        Some(url.to_string())
                    }
                    LinkIntent::ModulePreload(ref url) => Some(format!("modulepreload:{url}")),
                    LinkIntent::None => None,
                };
                let prev = state.load.linked.get(&node).cloned();
                if name == "href" && prev != current_key {
                    clear_link_cached(&mut state, node);
                    state.load.linked.remove(&node);
                }
                if prev.is_some() && prev == current_key {
                    // Same URL already fetched or in flight (e.g. `preload` -> `stylesheet`):
                    // activate or deactivate cached sheet without issuing a second request.
                    sync_link_sheet(&mut state, node, false);
                    false
                } else {
                    if current_key.is_none() {
                        sync_link_sheet(&mut state, node, false);
                        false
                    } else {
                        true
                    }
                }
            }
            _ => false,
        }
    };
    if should_discover {
        discover(context, node);
    }
}

/// Removes a `<link>` element's cached source text and active cascade sheets (used when `href`
/// switches to a different resource).
fn clear_link_cached(state: &mut State, node: NodeId) {
    state.link_sources.remove(&node);
    state.cssom.release_element(node);
    remove_link_sheets(state, node);
}

/// Removes `SheetOwner::Link(node)` and its `@import` sheets from the cascade, flagging
/// `sheets_changed()` if any removed sheet affected styles.
fn remove_link_sheets(state: &mut State, node: NodeId) {
    let mut removed = false;
    state.sheets.retain(|r| {
        let drop_it = matches!(
            r.owner,
            SheetOwner::Link(id) | SheetOwner::Import(id, _) if id == node
        );
        if drop_it {
            removed = true;
        }
        !drop_it
    });
    let prefix = format!("import:{node}:");
    state.load.requested.retain(|k| !k.starts_with(&prefix));
    if removed {
        state.sheets_changed();
    }
}

/// Synchronizes a `<link>` element's participation in `state.sheets` from its cached
/// `link_sources` according to its current `rel`, `disabled`, and `media` attributes.
fn sync_link_sheet(state: &mut State, node: NodeId, blocking_imports: bool) {
    if !link_is_active(state, node) {
        remove_link_sheets(state, node);
        return;
    }
    let Some((text, url)) = state.link_sources.get(&node).cloned() else {
        return;
    };
    let owner = SheetOwner::Link(node);
    if state.sheets.iter().any(|r| r.owner == owner) {
        return;
    }
    let tree = state.dom.root_of(node);
    let sheet = Sheet::parse(&text).with_base(url.clone());
    state.cssom.release_element(node);
    state.sheets.push(SheetRecord { owner, sheet, tree });
    // Where its element is in the page, not when it came.
    state.order_sheets();
    state.sheets_changed();
    let top = ImportScope::default();
    request_imports(state, (node, &[]), &text, &url, &top, blocking_imports);
}

/// A `<style>` joined the document, or its text changed: the sheets it `@import`s are asked
/// for, and its `load` is heard once they are in (at once when it imports nothing new).
pub(super) fn style_updated(context: &mut Context, node: NodeId) {
    let state = shared(context);
    let mut state = state.borrow_mut();
    let text = state.dom.child_text(node);
    let base = state.base_url();
    let coming = |state: &State| state.load.imports_coming.get(&node).copied().unwrap_or(0);
    let before = coming(&state);
    let top = ImportScope::default();
    request_imports(&mut state, (node, &[]), &text, &base, &top, false);
    if coming(&state) > before {
        state.load.link_events.insert(node, "load");
    } else if !state.load.link_events.contains_key(&node) {
        state.load.notices.push((node, "load"));
    }
}

/// Whether the sheet of `node` holds back scripts and the first paint: the page's parser made
/// the link, in `<head>`.
fn blocks(state: &State, node: NodeId) -> bool {
    state.dom.is_parser_made(node) && state.dom.parent(node) == Some(state.dom.head)
}

fn release(state: &mut State, blocking: bool) {
    if blocking {
        state.load.blocking_sheets = state.load.blocking_sheets.saturating_sub(1);
    }
}

/// A stylesheet (or `<link rel="preload" as="style">`) has come, or has not.
pub(super) fn fetched(
    doc: &Document,
    node: NodeId,
    blocking: bool,
    requested_url: &str,
    result: LoadResult,
) {
    let ok = result.body.is_ok() && result.status < 400;
    let stale = {
        let mut state = doc.state.borrow_mut();
        release(&mut state, blocking);
        let stale = state.load.linked.get(&node).map(String::as_str) != Some(requested_url);
        if !stale
            && let Ok(bytes) = &result.body
            && ok
            && state.dom.is_connected(node)
        {
            let environment = state.dom.encoding_of(node);
            let text = read_style_sheet(bytes, result.mime.as_deref(), environment);
            state.link_sources.insert(node, (text, result.url.clone()));
            sync_link_sheet(&mut state, node, blocking);
        }
        stale
    };
    if stale {
        return;
    }
    let kind = if ok { "load" } else { "error" };
    // The event is heard once what the sheet imports is in.
    let mut state = doc.state.borrow_mut();
    if state.load.imports_coming.get(&node).is_some_and(|n| *n > 0) {
        state.load.link_events.insert(node, kind);
    } else {
        state.load.notices.push((node, kind));
    }
}

/// A sheet `@import`ed by a `<link>`'s has come: its rules go in just before the sheet that
/// imported it, after the imports before it.
pub(super) fn imported(
    doc: &Document,
    (node, rank, blocking): (NodeId, Vec<usize>, bool),
    result: LoadResult,
) {
    let mut state = doc.state.borrow_mut();
    release(&mut state, blocking);
    take_import(&mut state, (node, rank), &result, blocking);
    // This one is in, or never will be: the link's event waits for the rest.
    let coming = state.load.imports_coming.entry(node).or_default();
    *coming = coming.saturating_sub(1);
    if *coming == 0
        && let Some(kind) = state.load.link_events.remove(&node)
        // An element taken out of the page meanwhile hears nothing.
        && state.dom.is_connected(node)
    {
        state.load.notices.push((node, kind));
    }
}

/// Puts the sheet an import came with among the page's, and asks for what it imports.
fn take_import(
    state: &mut State,
    (node, rank): (NodeId, Vec<usize>),
    result: &LoadResult,
    blocking: bool,
) {
    let scope = (state.load.import_scopes)
        .remove(&(node, rank.clone()))
        .unwrap_or_default();
    let Ok(bytes) = &result.body else { return };
    // A `<style>`'s sheet is read when the styles are next worked out: its element stands
    // for it.
    let linked = state
        .sheets
        .iter()
        .any(|r| r.owner == SheetOwner::Link(node))
        || (state.dom.is_connected(node)
            && state.dom.get(node).and_then(|n| n.tag()) == Some("style"));
    if result.status >= 400 || !linked {
        return;
    }
    let environment = state.dom.encoding_of(node);
    let text = read_style_sheet(bytes, result.mime.as_deref(), environment);
    let tree = state.dom.root_of(node);
    let sheet = Sheet::imported(&text, &scope).with_base(result.url.clone());
    let owner = SheetOwner::Import(node, rank.clone());
    state.sheets.push(SheetRecord { owner, sheet, tree });
    state.order_sheets();
    state.sheets_changed();
    request_imports(state, (node, &rank), &text, &result.url, &scope, blocking);
}

/// Asks for the sheets `text` `@import`s, relative to `from`, for the `<link>` `node`; `parent`
/// is the path of the sheet that names them, and `inside` what it was itself imported under.
fn request_imports(
    state: &mut State,
    (node, parent): (NodeId, &[usize]),
    text: &str,
    from: &Url,
    inside: &ImportScope,
    blocking: bool,
) {
    let ranks: Vec<String> = parent.iter().map(usize::to_string).collect();
    // A layer without a name is one of its own: no author writes a name with a space in it.
    let unnamed = |nth| format!("import {node} {} {nth}", ranks.join(" "));
    for import in imports(text, inside, unnamed) {
        let Ok(url) = from.join(&import.href) else {
            continue;
        };
        let key = format!("import:{node}:{url} {}", import.rule);
        if !state.load.requested.insert(key) {
            continue;
        }
        let count = state
            .load
            .import_ranks
            .entry((node, parent.to_vec()))
            .or_default();
        *count += 1;
        let mut path = parent.to_vec();
        path.push(*count);
        *state.load.imports_coming.entry(node).or_default() += 1;
        // A sheet for another medium holds nothing back.
        let blocking = blocking && import.scope.applies(&state.env);
        state.load.blocking_sheets += usize::from(blocking);
        (state.load.import_scopes).insert((node, path.clone()), import.scope);
        state
            .load
            .wanted
            .push((url, Wait::Import(node, path, blocking)));
    }
}
