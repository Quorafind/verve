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

/// 首次发现时不阻塞的表不会因属性变化升级。原来阻塞的表暂时不匹配时，
/// 保留在途请求与 load 事件，重新匹配仍可等待同一份响应。
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum SheetBlock {
    Never,
    Active,
    Suspended,
    Superseded,
}

impl super::Load {
    /// 等待者既可能独占请求，也可能附在预加载或合并的请求上。
    /// 只改目标元素的等待状态，不能取消兄弟元素共用的传输。
    fn update_sheet_blocks(&mut self, mut update: impl FnMut(NodeId, SheetBlock) -> SheetBlock) {
        use super::preload::PreloadEntry;
        let shared = self.preloads.values_mut().flat_map(|entry| match entry {
            PreloadEntry::Fetching(waiters) | PreloadEntry::Sheets { waiters, .. } => {
                waiters.as_mut_slice()
            }
            PreloadEntry::Done(_) => &mut [],
        });
        for wait in self.waiting.values_mut().chain(shared) {
            let Wait::Sheet { node, blocking, .. } = wait else {
                continue;
            };
            let next = update(*node, *blocking);
            if next != *blocking {
                self.blocking_sheets -= usize::from(*blocking == SheetBlock::Active);
                self.blocking_sheets += usize::from(next == SheetBlock::Active);
                *blocking = next;
            }
        }
    }

    fn set_sheet_block(&mut self, node: NodeId, active: bool) {
        self.update_sheet_blocks(|owner, old| match old {
            SheetBlock::Active if owner == node && !active => SheetBlock::Suspended,
            SheetBlock::Suspended if owner == node && active => SheetBlock::Active,
            _ => old,
        });
    }

    pub(crate) fn suspend_detached_sheets(&mut self, dom: &crate::dom::Dom) {
        self.update_sheet_blocks(|node, old| {
            if old == SheetBlock::Active
                && (dom.parent(node) != Some(dom.head) || !dom.is_connected(node))
            {
                SheetBlock::Suspended
            } else {
                old
            }
        });
    }

    pub(crate) fn unlink_sheet(&mut self, node: NodeId) {
        if self.linked.remove(&node).is_some() {
            // A → B → A 时，第一份 A 即使和最新 URL 相同也不能再次交付。
            self.update_sheet_blocks(|owner, old| {
                if owner == node {
                    SheetBlock::Superseded
                } else {
                    old
                }
            });
        }
        self.style_preloads.remove(&node);
        self.link_events.remove(&node);
        self.notices.retain(|(owner, _)| *owner != node);
        self.forget_sheet_imports(node);
    }

    fn forget_sheet_imports(&mut self, node: NodeId) {
        let prefix = format!("import:{node}:");
        self.requested.retain(|key| !key.starts_with(&prefix));
    }
}

// 这里只读小写的普通属性。直接借用节点上的原文，避免每次分类都复制 href、
// 转换整段 rel 并为各个令牌分配字符串。
fn link_attr<'a>(state: &'a State, node: NodeId, name: &str) -> Option<&'a str> {
    state.dom.get(node)?.attr(name)
}

fn rel_tokens(state: &State, node: NodeId) -> std::str::SplitWhitespace<'_> {
    link_attr(state, node, "rel")
        .unwrap_or_default()
        .split_whitespace()
}

fn link_url(state: &State, node: NodeId) -> Option<Url> {
    let trimmed = link_attr(state, node, "href")?.trim_ascii();
    if trimmed.is_empty() {
        return None;
    }
    state.parse_url_for(node, trimmed).ok()
}

fn alternate(state: &State, node: NodeId) -> bool {
    !state.load.explicitly_enabled.contains(&node)
        && rel_tokens(state, node).any(|token| token.eq_ignore_ascii_case("alternate"))
}

fn matches_media(state: &State, node: NodeId) -> bool {
    link_attr(state, node, "media")
        .is_none_or(|media| media.trim().is_empty() || MediaQuery::new(media).matches(&state.env))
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
    let is_alternate =
        linked && rel_tokens(state, node).any(|token| token.eq_ignore_ascii_case("alternate"));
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
        && rel_tokens(state, node).any(|t| t.eq_ignore_ascii_case("stylesheet"))
        && link_attr(state, node, "disabled").is_none()
}

fn classify_link(state: &State, node: NodeId) -> LinkIntent {
    let mut tokens = rel_tokens(state, node);
    let Some(url) = link_url(state, node) else {
        return LinkIntent::None;
    };
    if tokens
        .clone()
        .any(|t| t.eq_ignore_ascii_case("modulepreload"))
    {
        return LinkIntent::ModulePreload(url);
    }
    if tokens.clone().any(|t| t.eq_ignore_ascii_case("stylesheet"))
        && link_attr(state, node, "disabled").is_none()
    {
        let blocking = blocks(state, node) && !alternate(state, node) && matches_media(state, node);
        return LinkIntent::Stylesheet { url, blocking };
    }
    if tokens.any(|t| t.eq_ignore_ascii_case("preload")) {
        let dest = link_attr(state, node, "as").unwrap_or_default();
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

// 离树期间修改 href 不会触发已连接元素的属性回调。重挂时先撤销旧等待者，
// 避免 A → B → A 重新激活首个 A，或让旧响应抢先触发新链接的 load。
fn reuse_link(state: &mut State, node: NodeId, key: &str) -> bool {
    let Some(previous) = state.load.linked.get(&node) else {
        return false;
    };
    if previous == key {
        return true;
    }
    clear_link_cached(state, node);
    false
}

/// A `<link>` joined the document: a stylesheet, style preload, or modulepreload is asked for,
/// and any icon or `preconnect`/`dns-prefetch` hint is noted.
pub(super) fn discover(context: &mut Context, node: NodeId) {
    let (wanted, preconnect) = {
        let state = shared(context);
        let mut state = state.borrow_mut();
        let mut tokens = rel_tokens(&state, node);
        let is_preconnect = tokens.clone().any(|t| t.eq_ignore_ascii_case("preconnect"));
        let is_dns_prefetch = tokens
            .clone()
            .any(|t| t.eq_ignore_ascii_case("dns-prefetch"));
        if tokens.any(|t| {
            t.as_bytes()
                .last_chunk::<4>()
                .is_some_and(|suffix| suffix.eq_ignore_ascii_case(b"icon"))
        }) && let Some(url) = link_url(&state, node)
        {
            state.load.icons.push(url.to_string());
        }
        let preconnect = if is_preconnect || is_dns_prefetch {
            link_url(&state, node).map(|url| {
                let origin = (!state.universal_access)
                    .then(|| state.document_origin(state.dom.node_document(node)));
                let attr = link_attr(&state, node, "crossorigin");
                super::preload::PreconnectHint::new(url, is_preconnect, attr, origin.as_deref())
            })
        } else {
            None
        };
        let wanted = match classify_link(&state, node) {
            LinkIntent::ModulePreload(url) => {
                let key = format!("modulepreload:{url}");
                if !reuse_link(&mut state, node, &key) {
                    state.load.style_preloads.remove(&node);
                    state.load.linked.insert(node, key);
                    state.load.module_preloads.push((node, url));
                }
                None
            }
            LinkIntent::Stylesheet { url, blocking } => {
                // 离树期间的属性修改不走已连接节点的激活路径，重新接入时也要核对凭证。
                invalidate_mismatched_preload(&mut state, node);
                let key = url.to_string();
                if reuse_link(&mut state, node, &key) {
                    if !state.link_sources.contains_key(&node) {
                        state.load.set_sheet_block(node, blocking);
                    }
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
                if reuse_link(&mut state, node, &key) {
                    None
                } else {
                    state.load.linked.insert(node, key.clone());
                    Some((url, false, false, key))
                }
            }
            LinkIntent::None => {
                // 以 disabled 状态重挂时不会发请求。仅同址的旧表可以在启用时恢复。
                if let Some(previous) = state.load.linked.get(&node)
                    && link_url(&state, node).as_ref().map(Url::as_str) != Some(previous.as_str())
                {
                    clear_link_cached(&mut state, node);
                }
                None
            }
        };
        (wanted, preconnect)
    };
    if let Some(hint) = preconnect {
        super::preload::hint_preconnect(context, hint);
    }
    if let Some((url, blocking, blocks_load, key)) = wanted {
        let attribute = shared(context).borrow().dom.get_attr(node, "crossorigin");
        let cors = CorsMode::of_attribute(attribute.as_deref());
        if !blocks_load {
            shared(context)
                .borrow_mut()
                .load
                .style_preloads
                .insert(node, cors);
        }
        net::start_as(
            context,
            (url, Destination::Style),
            Vec::new(),
            (cors, Some(node)),
            Wait::Sheet {
                node,
                blocking: if blocking {
                    SheetBlock::Active
                } else {
                    SheetBlock::Never
                },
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
        // 只在样式表真正启用时检查预加载，单改 crossorigin 不触发请求。
        if matches!(name, "rel" | "disabled") {
            invalidate_mismatched_preload(&mut state, node);
        }
        if matches!(name, "media" | "disabled" | "rel")
            && state.load.linked.contains_key(&node)
            && !state.link_sources.contains_key(&node)
            && state.dom.is_parser_made(node)
        {
            let active = matches!(
                classify_link(&state, node),
                LinkIntent::Stylesheet { blocking: true, .. }
            );
            state.load.set_sheet_block(node, active);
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

fn invalidate_mismatched_preload(state: &mut State, node: NodeId) {
    if let Some(&old) = state.load.style_preloads.get(&node)
        && link_has_sheet(state, node)
        && old != CorsMode::of_attribute(state.dom.get_attr(node, "crossorigin").as_deref())
    {
        clear_link_cached(state, node);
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
    let Some(LinkSource {
        text,
        url,
        shareable,
        ..
    }) = state.link_sources.get(&node).cloned()
    else {
        return;
    };
    let tree = state.dom.root_of(node);
    let effective = state.cssom.changed_text(node);
    let original = effective.is_none();
    let content = effective.map_or_else(|| Arc::clone(&text), Arc::from);
    let sheet = parse_link_sheet(
        state,
        &url,
        content,
        original && shareable && tree == state.dom.document,
    );
    // 重复外链只保留一份不可变文本。CSSOM 修改后的规则不能替换网络原文。
    if original && let Some(source) = state.link_sources.get_mut(&node) {
        source.text = sheet.shared_source();
    }
    state.add_link_sheet(SheetRecord { owner, sheet, tree });
    let top = ImportScope::default();
    request_imports(state, (node, &[]), &text, &url, &top, blocking_imports);
}

// 仅复用已解析的外链规则。相对地址已按最终响应 URL 解析，@import 另有自己的作用域。
// 每个节点仍独立持有 CSSOM、来源权限和级联位置。先查本页，保留重复外链的同一份 id。
fn parse_link_sheet(state: &State, url: &Url, text: Arc<str>, shareable: bool) -> Sheet {
    if let Some(record) = state.sheets.iter().find(|record| {
        matches!(record.owner, SheetOwner::Link(_))
            && record.sheet.base() == Some(url)
            && record.sheet.source() == text.as_ref()
    }) {
        return record.sheet.clone();
    }
    if shareable
        && let Some(cache) = &state.link_sheet_cache
        && matches!(state.url.scheme(), "http" | "https")
    {
        let origin = state.document_origin(state.dom.document);
        if origin != "null" {
            return cache.parse(&origin, url, text);
        }
    }
    Sheet::from_link(text, url.clone())
}

// 仅让服务器明确标记公开且不可变的样式表跨文档复用。遇到带引号的扩展指令时保守回退，
// 避免误把引号中的逗号当作指令分隔符。这不会改变 HTTP 缓存及重新验证行为。
fn public_sheet(headers: &[(String, String)]) -> bool {
    let mut public = false;
    let mut immutable = false;
    for (_, value) in headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("cache-control"))
    {
        if value.contains('"') {
            return false;
        }
        for item in value.split(',').map(str::trim) {
            let name = item.split('=').next().unwrap_or_default().trim();
            if ["private", "no-store", "no-cache"]
                .iter()
                .any(|d| name.eq_ignore_ascii_case(d))
            {
                return false;
            }
            public |= item.eq_ignore_ascii_case("public");
            immutable |= item.eq_ignore_ascii_case("immutable");
        }
    }
    public && immutable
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
    blocking: SheetBlock,
    was_preload: bool,
    requested_url: &str,
    cors: CorsMode,
    received: net::Received,
) {
    if blocking == SheetBlock::Superseded {
        return;
    }
    let suspended = blocking == SheetBlock::Suspended;
    let blocking = blocking == SheetBlock::Active;
    let mut state = doc.state.borrow_mut();
    release(&mut state, blocking);
    // 换凭证后 URL 可能完全相同，原预加载的迟到响应不能覆盖新表或触发事件。
    if state.load.linked.get(&node).map(String::as_str) != Some(requested_url)
        || (was_preload && state.load.style_preloads.get(&node) != Some(&cors))
    {
        return;
    }
    if !state.dom.is_connected(node) {
        state.load.linked.remove(&node);
        state.load.style_preloads.remove(&node);
        return;
    }
    let clean = origin_clean(&state, node, requested_url, &received);
    let from_network = matches!(received.origin, net::Origin::Fetch { .. });
    let result = received.result;
    let mime_ok = supports_css(&state, node, &result, clean);
    let cors_ok = cors == CorsMode::NoCors || clean;
    let http_ok = (200..300).contains(&result.status);
    let ok = result.body.is_ok() && http_ok && mime_ok && cors_ok;
    // 普通样式表不需要再解析一次 href。仍以响应到达时的 rel 判断预加载是否已启用。
    let preload = rel_tokens(&state, node).any(|t| t.eq_ignore_ascii_case("preload"))
        && matches!(classify_link(&state, node), LinkIntent::PreloadStyle(_));
    let associate = (result.status == 0 || result.body.is_ok()) && link_has_sheet(&state, node);
    if (preload || suspended) && ok || associate {
        // 网络拒绝与 HTTP 错误都不解析正文。后者仍保留真实响应的来源标志。
        let text = match &result.body {
            Ok(bytes) if ok => {
                read_style_sheet(bytes, result.mime.as_deref(), state.dom.encoding_of(node))
            }
            _ => String::new(),
        };
        let origin_clean = clean && (!http_ok || mime_ok);
        let shareable = ok
            && clean
            && from_network
            && result.status == 200
            && matches!(result.url.scheme(), "http" | "https")
            && public_sheet(&result.headers);
        state.link_sources.insert(
            node,
            LinkSource {
                text: text.into(),
                url: result.url,
                origin_clean,
                shareable,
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
    fn forget_releases_pending_style_preload_modes() {
        let mut load = crate::load::Load::default();
        load.style_preloads.insert(1, CorsMode::NoCors);
        load.style_preloads.insert(2, CorsMode::NoCors);
        load.forget(&std::collections::HashSet::from([1]));
        assert!(!load.style_preloads.contains_key(&1));
        assert_eq!(load.style_preloads.get(&2), Some(&CorsMode::NoCors));
    }

    #[test]
    fn parsed_link_cache_needs_explicit_public_immutable_response() {
        fn allowed(value: &str) -> bool {
            public_sheet(&[("Cache-Control".into(), value.into())])
        }
        assert!(allowed("PUBLIC, max-age=600, ImmUtable"));
        assert!(!public_sheet(&[]));
        for value in [
            "",
            "max-age=600",
            "public",
            "immutable",
            "public, immutable, PRIVATE",
            "NO-STORE, public, immutable",
            "public, no-cache, immutable",
            "immutable, x=\"dummy,public,test\"",
            "not-public, immutable",
        ] {
            assert!(!allowed(value), "{value}");
        }
        assert!(!public_sheet(&[
            ("Cache-Control".into(), "public, immutable".into()),
            ("cache-control".into(), "private".into())
        ]));
    }

    #[test]
    fn parsed_link_cache_is_scoped_to_top_document_origin_and_network_text() {
        let url = Url::parse("https://static.test/main.css").unwrap();
        let owner = Url::parse("https://docs.test/path").unwrap();
        let mut state = State::new(owner.clone());
        let cache = crate::css::LinkSheetCache::default();
        state.link_sheet_cache = Some(cache.clone());
        let parse = |state: &State, permitted: bool| {
            parse_link_sheet(state, &url, "a{color:red}".into(), permitted)
        };
        let a = parse(&state, true);
        let mut other = State::new(owner.join("/somewhere-else").unwrap());
        other.link_sheet_cache = Some(cache.clone());
        let b = parse(&other, true);
        assert!(Arc::ptr_eq(&a.shared_source(), &b.shared_source()));
        assert_ne!(a.id(), b.id());
        assert!(!Arc::ptr_eq(
            &a.shared_source(),
            &parse(&other, false).shared_source()
        ));
        let mut isolated = State::new(Url::parse("https://unrelated.test/").unwrap());
        isolated.link_sheet_cache = Some(cache);
        assert!(!Arc::ptr_eq(
            &a.shared_source(),
            &parse(&isolated, true).shared_source()
        ));
    }

    #[test]
    fn link_reuse_requires_the_same_response_url_and_source() {
        let url = Url::parse("https://example.org/css/main.css").expect("url");
        let text = "body { background: url(tile.png) }";
        let mut state = State::new(url.clone());
        let sheet = parse_link_sheet(&state, &url, text.into(), false);
        let id = sheet.id();
        state.sheets = vec![SheetRecord {
            owner: SheetOwner::Link(1),
            sheet,
            tree: 0,
        }];
        let duplicate = parse_link_sheet(&state, &url, text.into(), true);
        assert_eq!(duplicate.id(), id);
        assert!(Arc::ptr_eq(
            &state.sheets[0].sheet.shared_source(),
            &duplicate.shared_source()
        ));
        let redirected = url.join("/other/main.css").expect("redirect");
        let other = parse_link_sheet(&state, &redirected, text.into(), true);
        assert_ne!(other.id(), id);
        assert_eq!(other.base(), Some(&redirected));
        assert_ne!(
            parse_link_sheet(&state, &url, "body{}".into(), true).id(),
            id
        );
        state.sheets[0].owner = SheetOwner::Import(
            1,
            Box::new(ImportSource {
                path: vec![1],
                href: url.to_string(),
                origin_clean: true,
            }),
        );
        assert_ne!(parse_link_sheet(&state, &url, text.into(), true).id(), id);
    }

    #[test]
    fn parser_and_preload_keep_network_cache_control_when_js_overrides_headers_get() {
        use verve::transport::{Transport, TransportReply, TransportRequest};
        struct Css;
        impl Transport for Css {
            fn start(&self, request: TransportRequest, reply: TransportReply) {
                let mut headers = vec![
                    ("Content-Type".into(), "text/css".into()),
                    ("Cache-Control".into(), "public, immutable".into()),
                    ("Access-Control-Allow-Origin".into(), "*".into()),
                ];
                if request.url.path() == "/private.css" {
                    headers.push(("Cache-Control".into(), "no-store".into()));
                }
                reply.head(200, "OK".into(), headers);
                reply.chunk(b"body {color: green}".to_vec());
                reply.end();
            }
            fn pull(&self, _: u64) {}
            fn cancel(&self, _: u64) {}
        }
        std::thread::Builder::new()
            .stack_size(16 << 20)
            .spawn(|| {
                let cache = crate::css::LinkSheetCache::default();
                let visit = || {
                    let mut runtime = verve::Runtime::new();
                    let doc = crate::install(&mut runtime, crate::Options::default()).unwrap();
                    doc.set_link_sheet_cache(cache.clone());
                    runtime.set_permissions(verve::Permissions::all());
                    runtime.set_transport(Some(Arc::new(Css)));
                    runtime
                        .eval(
                            r#"
                        const get = Headers.prototype.get;
                        Headers.prototype.get = function(name) {
                            if (name === "cache-control") throw Error("unsupported hook");
                            return get.call(this, name);
                        };
                    "#,
                        )
                        .unwrap();
                    doc.load_html(
                        &mut runtime,
                        "https://app.test/",
                        r#"
                        <link id=a rel=stylesheet crossorigin href=https://cdn.test/a.css>
                        <link id=b rel=stylesheet crossorigin href=https://cdn.test/private.css>
                        <link id=c rel=preload as=style crossorigin href=https://cdn.test/pre.css>
                    "#,
                    );
                    for _ in 0..24 {
                        runtime.run_network_until(None);
                        runtime.run_microtasks();
                        doc.pump_loads(&mut runtime);
                    }
                    runtime
                        .eval("document.getElementById('c').rel = 'stylesheet';")
                        .unwrap();
                    let state = doc.state.borrow();
                    ["a", "b", "c"].map(|id| {
                        let node = state.dom.element_by_id(state.dom.document, id).unwrap();
                        let source = &state.link_sources[&node];
                        assert_eq!(&*source.text, "body {color: green}");
                        assert_eq!(source.shareable, id != "b", "{id}");
                        Arc::clone(&source.text)
                    })
                };
                let first = visit();
                let again = visit();
                assert!(Arc::ptr_eq(&first[0], &again[0]));
                assert!(!Arc::ptr_eq(&first[1], &again[1]));
                assert!(Arc::ptr_eq(&first[2], &again[2]));
            })
            .unwrap()
            .join()
            .unwrap();
    }

    #[test]
    fn append_link_recounts_pseudo_counters_after_same_batch_reorder() {
        use crate::css::{ContentItem, PseudoElement};

        std::thread::Builder::new()
            .stack_size(16 << 20)
            .spawn(|| {
                let mut runtime = verve::Runtime::new();
                let doc = crate::install(&mut runtime, crate::Options::default()).expect("dom");
                runtime.eval(r#"
                    const style = document.createElement('style');
                    style.textContent = '.root{counter-reset:n}.root i{counter-increment:n}.root i::before{content:counter(n)}';
                    document.head.appendChild(style);
                    const link = document.createElement('link');
                    link.id = 'first';
                    link.rel = 'stylesheet';
                    document.head.appendChild(link);
                    document.body.innerHTML = '<section class="root" id="root"><i id="a"></i><i id="b"></i></section>';
                "#).expect("fixture");
                doc.restyle_for_bench();
                let [parent, a, b, link] = {
                    let state = doc.state.borrow();
                    ["root", "a", "b", "first"].map(|id| {
                        state.dom.element_by_id(state.dom.document, id).expect("node")
                    })
                };
                let check = |first, second| {
                    let mismatched = doc.restyle_disagreements();
                    assert!(mismatched.is_empty(), "{mismatched:?}");
                    let view = doc.view.borrow();
                    let parts = view.computed.pseudo();
                    for (node, expected) in [(first, "1"), (second, "2")] {
                        assert_eq!(
                            parts[&(node, PseudoElement::Before)].content,
                            vec![ContentItem::Text(expected.into())]
                        );
                    }
                };
                check(a, b);
                {
                    // 直接在同一批次移动节点和追加表，避免脚本读样式时中途刷新。
                    let mut state = doc.state.borrow_mut();
                    state.dom.append(parent, a);
                    state.link_sources.insert(
                        link,
                        LinkSource {
                            text: ".root { width: 111px }".into(),
                            url: Url::parse("https://cdn.test/reorder.css").expect("url"),
                            origin_clean: true,
                            shareable: false,
                        },
                    );
                    sync_link_sheet(&mut state, link, false);
                    assert!(state.append_from.is_some());
                }
                check(b, a);
            })
            .expect("thread")
            .join()
            .expect("link append with counters");
    }

    #[test]
    fn append_link_targets_preserve_dirty_subtrees_order_and_future_matches() {
        std::thread::Builder::new()
            .stack_size(16 << 20)
            .spawn(|| {
                let mut runtime = verve::Runtime::new();
                let doc = crate::install(&mut runtime, crate::Options::default()).expect("dom");
                runtime.eval(r#"
                    for (const id of ['first', 'next', 'later', 'duplicate', 'global']) {
                        const link = document.createElement('link');
                        link.id = id;
                        link.rel = 'stylesheet';
                        document.head.appendChild(link);
                    }
                    document.body.innerHTML = '<section class="root"><div class="sample"><span class="leaf"></span></div></section><i></i>';
                "#).expect("fixture");
                doc.restyle_for_bench();
                let add = |id: &str, css: &str, localized: bool| {
                    let mut state = doc.state.borrow_mut();
                    let node = state.dom.element_by_id(state.dom.document, id).expect("link");
                    state.link_sources.insert(node, LinkSource {
                        text: css.into(),
                        url: Url::parse("https://cdn.test/common.css").expect("url"),
                        origin_clean: true,
                        shareable: false,
                    });
                    sync_link_sheet(&mut state, node, false);
                    assert_eq!(state.append_from.is_some(), localized, "{id}");
                };
                let check = || assert!(doc.restyle_disagreements().is_empty());
                let css = ".root .sample { --w: 23px; color: green } .sample .leaf { width: var(--w) }";
                add("next", css, true);
                check();
                runtime.eval("document.querySelector('i').style.height = '11px'").unwrap();
                add("first", ".sample { color: blue }", true);
                check();
                add("later", ".future { height: 27px }", true);
                check();
                runtime.eval("document.querySelector('i').className = 'future'").unwrap();
                check();
                add("duplicate", css, false);
                check();
                add("global", "@layer theme { .sample { color: orange } }", false);
                check();
            })
            .expect("thread")
            .join()
            .expect("link append");
    }

    fn append_oracle(run: fn(&Document, &mut verve::Runtime)) {
        std::thread::Builder::new()
            .stack_size(16 << 20)
            .spawn(move || {
                let mut rt = verve::Runtime::new();
                let doc = crate::install(&mut rt, crate::Options::default()).expect("DOM");
                rt.eval(
                    r#"
                    document.documentElement.className = 'document-root';
                    const style = document.createElement('style');
                    style.textContent = '.leaf { width:var(--w, 5px) } .port { width:25vw }';
                    document.head.appendChild(style);
                    for (const id of ['a', 'b', 'c', 'd']) {
                        const link = document.createElement('link');
                        link.id = id;
                        link.rel = 'stylesheet';
                        document.head.appendChild(link);
                    }
                    document.body.innerHTML = '<section id="host" class="host"><i id="leaf" class="leaf"></i></section><div id="other" class="port"></div>';
                    "#,
                )
                .expect("fixture");
                doc.update();
                run(&doc, &mut rt);
            })
            .expect("thread")
            .join()
            .expect("append oracle");
    }

    fn oracle_node(doc: &Document, id: &str) -> NodeId {
        let state = doc.state.borrow();
        state
            .dom
            .element_by_id(state.dom.document, id)
            .expect("node")
    }

    fn oracle_link(doc: &Document, id: &str, text: &str) -> Option<u64> {
        let node = oracle_node(doc, id);
        let mut state = doc.state.borrow_mut();
        state.link_sources.insert(
            node,
            LinkSource {
                text: text.into(),
                url: Url::parse(&format!("https://cdn.test/{id}.css")).expect("url"),
                origin_clean: true,
                shareable: false,
            },
        );
        sync_link_sheet(&mut state, node, false);
        state.append_from
    }

    fn oracle_check(doc: &Document, full: bool, expected: &[(&str, &str, &str)]) {
        // 同时验证真正走到的路径和新建索引后的全量级联，避免全量回退掩盖漏算。
        assert_eq!(doc.update().changes.restyled_all, full);
        let differences = doc.restyle_disagreements();
        assert!(differences.is_empty(), "{differences:?}");
        let view = doc.view.borrow();
        for &(id, property, value) in expected {
            assert_eq!(
                view.computed.get(oracle_node(doc, id), property),
                Some(value),
                "{id}: {property}"
            );
        }
    }

    #[test]
    fn append_link_oracle_reverse_arrival_inherits_and_keeps_dirty_peer() {
        append_oracle(|doc, _| {
            let old = doc.state.borrow().sheets_key;
            let other = oracle_node(doc, "other");
            doc.state
                .borrow_mut()
                .dom
                .set_style(other, "height", "37px");
            // 后序链接先到，两个版本必须共同指向上次完成级联的版本。
            assert_eq!(oracle_link(doc, "b", ".host { --w: 41px }"), Some(old));
            assert_eq!(oracle_link(doc, "a", ".host { --w: 19px }"), Some(old));
            oracle_check(
                doc,
                false,
                &[("leaf", "width", "41px"), ("other", "height", "37px")],
            );

            // 旧链接顺序也发生变化时，新表的主体集合无法覆盖旧规则的优先级变化。
            let a = oracle_node(doc, "a");
            {
                let mut state = doc.state.borrow_mut();
                let head = state.dom.head;
                state.dom.append(head, a);
            }
            assert_eq!(oracle_link(doc, "c", ".port { height: 13px }"), None);
            oracle_check(
                doc,
                true,
                &[("leaf", "width", "19px"), ("other", "height", "37px")],
            );
        });
    }

    #[test]
    fn append_link_oracle_absent_subject_then_new_descendant() {
        append_oracle(|doc, _| {
            let old = doc.state.borrow().sheets_key;
            let css = ".ready > .future { height: 57px }";
            assert_eq!(oracle_link(doc, "a", css), Some(old));
            oracle_check(doc, false, &[]);
            let host = oracle_node(doc, "host");
            {
                let mut state = doc.state.borrow_mut();
                let dom = &mut state.dom;
                let child = dom.create_element("span");
                dom.set_attr(child, "id", "new");
                dom.set_attr(child, "class", "future");
                dom.append(host, child);
            }
            oracle_check(doc, false, &[]);
            let child = oracle_node(doc, "new");
            assert_eq!(doc.view.borrow().computed.get(child, "height"), None);
            // 只有祖先加入类名，必须用新表的祖先依赖让之前的非命中节点失效。
            doc.state.borrow_mut().dom.add_class_token(host, "ready");
            oracle_check(doc, false, &[("new", "height", "57px")]);
        });
    }

    #[test]
    fn append_link_oracle_root_and_layer_break_version_chain() {
        append_oracle(|doc, _| {
            let old = doc.state.borrow().sheets_key;
            assert_eq!(oracle_link(doc, "a", ".leaf { height: 20px }"), Some(old));
            assert_eq!(oracle_link(doc, "b", ".document-root { --w: 36px }"), None);
            assert_eq!(oracle_link(doc, "c", ".port { height: 47px }"), None);
            oracle_check(
                doc,
                true,
                &[("leaf", "width", "36px"), ("other", "height", "47px")],
            );
            let layered = "@layer system { .leaf { height: 63px !important } }";
            assert_eq!(oracle_link(doc, "d", layered), None);
            oracle_check(doc, true, &[("leaf", "height", "63px")]);
        });
    }

    #[test]
    fn append_link_oracle_pending_viewport_rejects_old_version() {
        append_oracle(|doc, rt| {
            let old = doc.state.borrow().sheets_key;
            doc.set_viewport(rt, 612., 444.);
            assert!(doc.view.borrow().computed.viewport_pending());
            let host = oracle_node(doc, "host");
            doc.state.borrow_mut().dom.set_style(host, "height", "16px");
            assert_eq!(oracle_link(doc, "a", ".host { --w: 23px }"), Some(old));
            oracle_check(
                doc,
                true,
                &[("other", "width", "153px"), ("leaf", "width", "23px")],
            );
            let next = doc.state.borrow().sheets_key;
            assert_eq!(oracle_link(doc, "b", ".leaf { height: 51px }"), Some(next));
            oracle_check(
                doc,
                false,
                &[("leaf", "height", "51px"), ("host", "height", "16px")],
            );
        });
    }

    #[test]
    fn append_link_rejects_unbounded_or_global_rules() {
        for css in [
            "div { width: 2px }",
            ".sample span { width: var(--w) }",
            ".a::before { content: 'a' }",
            ".a { counter-reset: line }",
            "@property --x { syntax: '<color>'; inherits: true; initial-value: red } .a { color: red }",
            "@keyframes fade { to { opacity: 1 } } .a { animation: fade 1s }",
            "@import 'other.css'; .a { width: 1px }",
        ] {
            assert!(Sheet::parse(css).append_targets().is_none(), "{css}");
        }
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
                    shareable: false,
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
