//! `<link>` elements: stylesheets that join the cascade once fetched, and the icons a page
//! names. A sheet the parser meets in `<head>` (and whose `media` is the screen's) holds back
//! scripts and the first paint; one the page adds, or one in `<body>`, only holds back `load`.

use std::sync::Arc;

use boa_engine::Context;
use url::Url;

use super::{CorsMode, Destination, Document, Wait, net};
use crate::charset::read_style_sheet;
use crate::css::{ImportScope, MediaQuery, Sheet, imports};
use crate::dom::NodeId;
use crate::state::{ImportSource, LinkSource, SheetOwner, SheetRecord, State, shared};

/// Resolved loading intent of a `<link>` element.
enum LinkIntent {
    None,
    Stylesheet { url: Url, blocking: bool },
    PreloadStyle(Url),
    ModulePreload(Url),
}

impl super::Load {
    pub(crate) fn unlink_sheet(&mut self, node: NodeId) {
        self.linked.remove(&node);
        self.link_events.remove(&node);
        self.notices.retain(|(owner, _)| *owner != node);
        self.forget_sheet_imports(node);
    }

    fn forget_sheet_imports(&mut self, node: NodeId) {
        let prefix = format!("import:{node}:");
        self.requested.retain(|key| !key.starts_with(&prefix));
    }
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

fn alternate(state: &State, node: NodeId) -> bool {
    !state.load.explicitly_enabled.contains(&node)
        && rel_tokens(state, node)
            .iter()
            .any(|token| token == "alternate")
}

fn matches_media(state: &State, node: NodeId) -> bool {
    let media = state.dom.get_attr(node, "media").unwrap_or_default();
    MediaQuery::new(&media).matches(&state.env)
}

/// 首选集合取决于表的加入顺序；树序只决定级联顺序，移除表不重选集合。
fn select_sheet(state: &mut State, node: NodeId) {
    let linked = state.dom.get(node).and_then(|item| item.tag()) == Some("link");
    if linked && (!state.link_sources.contains_key(&node) || !link_has_sheet(state, node)) {
        return;
    }
    let Some(document) = state.dom.document_of(node) else {
        return;
    };
    let is_alternate = linked
        && rel_tokens(state, node)
            .iter()
            .any(|token| token == "alternate");
    let title = state.dom.get_attr(node, "title").unwrap_or_default();
    if !is_alternate && !title.is_empty() && !state.load.preferred_styles.contains_key(&document) {
        state.load.preferred_styles.insert(document, title.clone());
        for (&other, source) in &state.link_sources {
            if state.dom.document_of(other) == Some(document)
                && alternate(state, other)
                && state.dom.get_attr(other, "title").as_ref() == Some(&title)
                && state.cssom.element_disabled(other)
            {
                let sheet = state.cssom.element_sheet(other, &source.text);
                state.cssom.set_disabled(sheet, false);
            }
        }
    }
    let disabled = if linked && state.load.explicitly_enabled.contains(&node) {
        false
    } else if title.is_empty() {
        is_alternate
    } else {
        state.load.preferred_styles.get(&document) != Some(&title)
    };
    if disabled || state.cssom.element_disabled(node) {
        let inline;
        let text: &str = if let Some(source) = state.link_sources.get(&node) {
            &source.text
        } else {
            inline = state.dom.child_text(node);
            &inline
        };
        let sheet = state.cssom.element_sheet(node, text);
        state.cssom.set_disabled(sheet, disabled);
        state.sheets_changed();
    }
}

/// 是否关联样式表；媒体不匹配或未选中的备用表仍有 CSSOM 对象。
pub(crate) fn link_has_sheet(state: &State, node: NodeId) -> bool {
    state.dom.is_connected(node)
        && state.dom.get(node).and_then(|n| n.tag()) == Some("link")
        && rel_tokens(state, node).iter().any(|t| t == "stylesheet")
        && state.dom.get_attr(node, "disabled").is_none()
}

fn classify_link(state: &State, node: NodeId) -> LinkIntent {
    let tokens = rel_tokens(state, node);
    let Some(url) = link_url(state, node) else {
        return LinkIntent::None;
    };
    if tokens.iter().any(|t| t == "modulepreload") {
        return LinkIntent::ModulePreload(url);
    }
    if tokens.iter().any(|t| t == "stylesheet") && state.dom.get_attr(node, "disabled").is_none() {
        let blocking = blocks(state, node) && !alternate(state, node) && matches_media(state, node);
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

/// 同文档已解码的 data: 内容不可变。只复用原文，不共享可写的 CSSOM 规则。
fn cached_data_sheet(state: &State, node: NodeId, url: &Url) -> Option<LinkSource> {
    if url.scheme() != "data" {
        return None;
    }
    let document = state.dom.node_document(node);
    state.link_sources.iter().find_map(|(other, source)| {
        (source.origin_clean && source.url == *url && state.dom.node_document(*other) == document)
            .then(|| source.clone())
    })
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
        let preconnect = if is_preconnect || is_dns_prefetch {
            link_url(&state, node).map(|url| {
                let origin = (!state.universal_access)
                    .then(|| state.document_origin(state.dom.node_document(node)));
                let attr = state.dom.get_attr(node, "crossorigin");
                super::preload::PreconnectHint::new(
                    url,
                    is_preconnect,
                    attr.as_deref(),
                    origin.as_deref(),
                )
            })
        } else {
            None
        };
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
                } else if let Some(source) = cached_data_sheet(&state, node, &url) {
                    state.load.linked.insert(node, key);
                    state.link_sources.insert(node, source);
                    select_sheet(&mut state, node);
                    sync_link_sheet(&mut state, node, blocking);
                    queue_sheet_event(&mut state, node, "load");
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
    if let Some(hint) = preconnect {
        super::preload::hint_preconnect(context, hint);
    }
    if let Some((url, blocking, blocks_load, key)) = wanted {
        let attribute = shared(context).borrow().dom.get_attr(node, "crossorigin");
        let cors = CorsMode::of_attribute(attribute.as_deref());
        net::start_as(
            context,
            (url, Destination::Style),
            Vec::new(),
            (cors, Some(node)),
            Wait::Sheet {
                node,
                blocking,
                blocks_load,
                url: key,
                cors,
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
        if name == "title"
            && state.dom.is_connected(node)
            && state.dom.get(node).and_then(|node| node.tag()) == Some("style")
        {
            select_sheet(&mut state, node);
            return;
        }
        if name == "disabled" && state.dom.get(node).and_then(|n| n.tag()) == Some("link") {
            if state.dom.get_attr(node, "disabled").is_some() {
                state.load.explicitly_enabled.remove(&node);
                state.cssom.release_element(node);
                remove_link_sheets(&mut state, node);
            } else {
                state.load.explicitly_enabled.insert(node);
            }
        }
        if !state.load.active
            || !state.dom.is_connected(node)
            || state.dom.get(node).and_then(|n| n.tag()) != Some("link")
        {
            return;
        }
        match name {
            "title" | "media" => {
                if name == "title" {
                    select_sheet(&mut state, node);
                }
                sync_link_sheet(&mut state, node, false);
                false
            }
            "disabled" => {
                if state.dom.get_attr(node, "disabled").is_some() {
                    false
                } else if state.load.linked.contains_key(&node) {
                    select_sheet(&mut state, node);
                    sync_link_sheet(&mut state, node, false);
                    false
                } else {
                    true
                }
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
                }
                if prev.is_some() && prev == current_key {
                    // Same URL already fetched or in flight (e.g. `preload` -> `stylesheet`):
                    // activate or deactivate cached sheet without issuing a second request.
                    if name == "rel" {
                        select_sheet(&mut state, node);
                    }
                    sync_link_sheet(&mut state, node, false);
                    false
                } else if current_key.is_none() {
                    sync_link_sheet(&mut state, node, false);
                    false
                } else {
                    true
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
    state.load.unlink_sheet(node);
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
    if removed {
        state.load.forget_sheet_imports(node);
        state.sheets_changed();
    }
}

/// Synchronizes a `<link>` element's participation in `state.sheets` from its cached
/// `link_sources` according to its current `rel`, `disabled`, and `media` attributes.
fn sync_link_sheet(state: &mut State, node: NodeId, blocking_imports: bool) {
    if !link_has_sheet(state, node) {
        state.cssom.release_element(node);
        remove_link_sheets(state, node);
        return;
    }
    if !matches_media(state, node) {
        remove_link_sheets(state, node);
        return;
    }
    let owner = SheetOwner::Link(node);
    if state.sheets.iter().any(|r| r.owner == owner) {
        return;
    }
    let Some(LinkSource { text, url, .. }) = state.link_sources.get(&node).cloned() else {
        return;
    };
    let tree = state.dom.root_of(node);
    let effective = state.cssom.changed_text(node);
    let original = effective.is_none();
    let content = effective.map_or_else(|| Arc::clone(&text), Arc::from);
    let sheet = parse_link_sheet(&state.sheets, &url, content);
    // 重复外链只保留一份不可变文本。CSSOM 修改后的规则不能替换网络原文。
    if original && let Some(source) = state.link_sources.get_mut(&node) {
        source.text = sheet.shared_source();
    }
    state.sheets.push(SheetRecord { owner, sheet, tree });
    // Where its element is in the page, not when it came.
    state.order_sheets();
    state.sheets_changed();
    let top = ImportScope::default();
    request_imports(state, (node, &[]), &text, &url, &top, blocking_imports);
}

// 仅复用已解析的外链规则。相对地址已按最终响应 URL 解析，@import 另有自己的作用域。
// 每个节点仍独立持有 CSSOM、来源权限和级联位置，移除最后一份时自动释放。
fn parse_link_sheet(sheets: &[SheetRecord], url: &Url, text: Arc<str>) -> Sheet {
    if let Some(record) = sheets.iter().find(|record| {
        matches!(record.owner, SheetOwner::Link(_))
            && record.sheet.base() == Some(url)
            && record.sheet.source() == text.as_ref()
    }) {
        return record.sheet.clone();
    }
    Sheet::from_link(text, url.clone())
}

/// A `<style>` joined the document, or its text changed: the sheets it `@import`s are asked
/// for, and its `load` is heard once they are in (at once when it imports nothing new).
pub(super) fn style_updated(context: &mut Context, node: NodeId) {
    let state = shared(context);
    let mut state = state.borrow_mut();
    let text = state.dom.child_text(node);
    select_sheet(&mut state, node);
    let base = state.base_url();
    let coming = |state: &State| state.load.imports_coming.get(&node).copied().unwrap_or(0);
    let before = coming(&state);
    let top = ImportScope::default();
    let blocking = state.dom.is_parser_made(node);
    request_imports(&mut state, (node, &[]), &text, &base, &top, blocking);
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

fn origin_clean(state: &State, node: NodeId, requested: &str, received: &net::Received) -> bool {
    let result = &received.result;
    if result.status == 0 || result.body.is_err() {
        return false;
    }
    if let net::Origin::Fetch { crossed, cors } = received.origin {
        match crossed {
            Some(_) if cors => return true,
            Some(true) => return false,
            None if matches!(result.url.scheme(), "http" | "https") => return false,
            _ => {}
        }
    }
    let document = state.dom.node_document(node);
    let origin = state.document_origin(document);
    let same = |url: &Url| {
        if url.scheme() == "data" {
            return true;
        }
        if origin != "null" {
            return state.schemes.origin_of(url) == origin;
        }
        // 自定义 Loader 可能没有注册标准源。不能将任意两个不透明源视为同源。
        let base = state.document_url(state.origin_document(document));
        matches!(received.origin, net::Origin::Loader)
            && !state.sandboxed(document, "allow-same-origin")
            && !net::is_network(url.scheme())
            && state
                .load
                .loader
                .as_ref()
                .is_some_and(|loader| loader.handles(url.scheme()))
            && url.scheme() == base.scheme()
            && url
                .host_str()
                .zip(base.host_str())
                .is_some_and(|(host, source)| host.eq_ignore_ascii_case(source))
            && url.port() == base.port()
    };
    same(&result.url)
        && (result.url.as_str() == requested || Url::parse(requested).is_ok_and(|url| same(&url)))
}

fn supports_css(state: &State, node: NodeId, result: &super::LoadResult, clean: bool) -> bool {
    let css = result
        .mime
        .as_deref()
        .is_some_and(|mime| super::frames::mime_essence(mime) == "text/css");
    let no_sniff = result.headers.iter().any(|(name, value)| {
        name.eq_ignore_ascii_case("x-content-type-options")
            && value.trim().eq_ignore_ascii_case("nosniff")
    });
    css || !no_sniff
        && (result.mime.is_none()
            || clean && state.dom.is_in_quirks_mode(state.dom.node_document(node)))
}

/// A stylesheet (or `<link rel="preload" as="style">`) has come, or has not.
pub(super) fn fetched(
    doc: &Document,
    node: NodeId,
    blocking: bool,
    requested_url: &str,
    cors: CorsMode,
    received: net::Received,
) {
    let mut state = doc.state.borrow_mut();
    release(&mut state, blocking);
    if state.load.linked.get(&node).map(String::as_str) != Some(requested_url) {
        return;
    }
    if !state.dom.is_connected(node) {
        state.load.linked.remove(&node);
        return;
    }
    let clean = origin_clean(&state, node, requested_url, &received);
    let result = received.result;
    let mime_ok = supports_css(&state, node, &result, clean);
    let cors_ok = cors == CorsMode::NoCors || clean;
    let http_ok = (200..300).contains(&result.status);
    let ok = result.body.is_ok() && http_ok && mime_ok && cors_ok;
    let preload = matches!(classify_link(&state, node), LinkIntent::PreloadStyle(_));
    let associate = (result.status == 0 || result.body.is_ok()) && link_has_sheet(&state, node);
    if preload && ok || associate {
        // 网络拒绝与 HTTP 错误都不解析正文。后者仍保留真实响应的来源标志。
        let text = match &result.body {
            Ok(bytes) if ok => {
                read_style_sheet(bytes, result.mime.as_deref(), state.dom.encoding_of(node))
            }
            _ => String::new(),
        };
        let origin_clean = clean && (!http_ok || mime_ok);
        state.link_sources.insert(
            node,
            LinkSource {
                text: text.into(),
                url: result.url,
                origin_clean,
            },
        );
        if associate {
            select_sheet(&mut state, node);
            sync_link_sheet(&mut state, node, blocking);
        }
    }
    let kind = if ok { "load" } else { "error" };
    queue_sheet_event(&mut state, node, kind);
}

fn queue_sheet_event(state: &mut State, node: NodeId, kind: &'static str) {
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
    (node, source, blocking): (NodeId, Box<ImportSource>, bool),
    received: net::Received,
) {
    let mut state = doc.state.borrow_mut();
    release(&mut state, blocking);
    take_import(&mut state, (node, source), &received, blocking);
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
    (node, mut source): (NodeId, Box<ImportSource>),
    received: &net::Received,
    blocking: bool,
) {
    let result = &received.result;
    let scope = (state.load.import_scopes)
        .remove(&(node, source.path.clone()))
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
    if !(200..300).contains(&result.status) || !linked {
        return;
    }
    source.origin_clean = origin_clean(state, node, &source.href, received);
    if !supports_css(state, node, result, source.origin_clean) {
        return;
    }
    let environment = state.dom.encoding_of(node);
    let text = read_style_sheet(bytes, result.mime.as_deref(), environment);
    let tree = state.dom.root_of(node);
    let mut sheet = Sheet::imported(&text, &scope).with_base(result.url.clone());
    sheet.set_scope_root(state.dom.parent(node));
    request_imports(
        state,
        (node, &source.path),
        &text,
        &result.url,
        &scope,
        blocking,
    );
    let owner = SheetOwner::Import(node, source);
    state.sheets.push(SheetRecord { owner, sheet, tree });
    state.order_sheets();
    state.sheets_changed();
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
        let source = Box::new(ImportSource {
            path,
            href: url.to_string(),
            origin_clean: false,
        });
        state
            .load
            .wanted
            .push((url, Wait::Import(node, source, blocking)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn link_reuse_requires_the_same_response_url_and_source() {
        let url = Url::parse("https://example.org/css/main.css").expect("url");
        let text = "body { background: url(tile.png) }";
        let sheet = parse_link_sheet(&[], &url, text.into());
        let id = sheet.id();
        let mut records = [SheetRecord {
            owner: SheetOwner::Link(1),
            sheet,
            tree: 0,
        }];
        let duplicate = parse_link_sheet(&records, &url, text.into());
        assert_eq!(duplicate.id(), id);
        assert!(Arc::ptr_eq(
            &records[0].sheet.shared_source(),
            &duplicate.shared_source()
        ));
        let redirected = url.join("/other/main.css").expect("redirect");
        let other = parse_link_sheet(&records, &redirected, text.into());
        assert_ne!(other.id(), id);
        assert_eq!(other.base(), Some(&redirected));
        assert_ne!(parse_link_sheet(&records, &url, "body{}".into()).id(), id);
        records[0].owner = SheetOwner::Import(
            1,
            Box::new(ImportSource {
                path: vec![1],
                href: url.to_string(),
                origin_clean: true,
            }),
        );
        assert_ne!(parse_link_sheet(&records, &url, text.into()).id(), id);
    }

    #[test]
    fn duplicate_links_keep_dom_order_media_and_independent_cssom() {
        std::thread::Builder::new()
            .stack_size(16 << 20)
            .spawn(|| {
                let mut runtime = verve::Runtime::new();
                let doc = crate::install(&mut runtime, crate::Options::default()).expect("dom");
                runtime
                    .eval(
                        "for (const id of ['a', 'b', 'c']) {
                        const link = document.createElement('link');
                        link.id = id;
                        link.setAttribute('rel', 'stylesheet');
                        if (id === 'c') link.setAttribute('media', 'print');
                        document.head.appendChild(link);
                    }",
                    )
                    .expect("links");
                let source = LinkSource {
                    text: "body { color: red }".into(),
                    url: Url::parse("https://example.org/main.css").expect("url"),
                    origin_clean: true,
                };
                let mut state = doc.state.borrow_mut();
                let [a, b, c] = ["a", "b", "c"].map(|id| {
                    state
                        .dom
                        .element_by_id(state.dom.document, id)
                        .expect("link")
                });
                for node in [c, b, a] {
                    state.link_sources.insert(node, source.clone());
                    sync_link_sheet(&mut state, node, false);
                }
                let links = |s: &State| {
                    s.sheets
                        .iter()
                        .filter_map(|r| match r.owner {
                            SheetOwner::Link(node) => Some((node, r.sheet.id())),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                };
                let before = links(&state);
                assert!(Arc::ptr_eq(
                    &state.link_sources[&a].text,
                    &state.link_sources[&b].text
                ));
                let id = before[0].1;
                assert_eq!(before, [(a, id), (b, id)]);
                drop(state);
                runtime
                    .eval(
                        "document.getElementById('a').sheet.deleteRule(0);
                     if (document.getElementById('b').sheet.cssRules.length !== 1)
                         throw Error('shared CSSOM');",
                    )
                    .expect("edit only the first link");
                let mut state = doc.state.borrow_mut();
                state.read_style_elements();
                let after = links(&state);
                assert_ne!(after[0].1, id);
                assert_eq!(after[1], (b, id));
            })
            .expect("spawn")
            .join()
            .expect("link reuse");
    }
}
