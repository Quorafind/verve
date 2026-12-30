//! Stylesheets: a `<style>`'s text read into rules, at-rules and their nesting.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

static NEXT_SHEET_ID: AtomicU64 = AtomicU64::new(1);

use super::animate::Keyframes;
use super::apply::says_revert;
use super::import::ImportScope;
use super::media::{ContainerQuery, MediaQuery};
use super::selector::{Pseudo, SelectorList, TargetedKey};
use super::supports;
use super::syntax::{matching_brace, split_outside, split_slices, strip_comments};
use crate::dom::NodeId;

/// Whether an address of `declaration`'s value is relative to its sheet's.
fn names_address(declaration: &Declaration) -> bool {
    if declaration.name.starts_with("--") {
        return false;
    }
    // 只比较左括号之前的 ASCII 后缀，避免为渐变、颜色和 var() 复制整段值。
    let bytes = declaration.value.as_bytes();
    declaration.value.match_indices('(').any(|(at, _)| {
        (at >= 3 && bytes[at - 3..at].eq_ignore_ascii_case(b"url"))
            || (at >= 9 && bytes[at - 9..at].eq_ignore_ascii_case(b"image-set"))
    })
}

/// Makes the addresses in `declarations` whole, `base` being their sheet's.
fn resolve_addresses(declarations: &mut [Declaration], base: &url::Url) {
    for declaration in declarations.iter_mut().filter(|d| names_address(d)) {
        let resolve = |address| super::serialize::resolved_address(base, address);
        if let Some(value) = super::serialize::with_urls(&declaration.value, &resolve) {
            declaration.value = value;
        }
    }
}

/// One declaration of a rule or an inline style.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Declaration {
    pub name: String,
    pub value: String,
    pub important: bool,
}

/// `color: red; padding: 4px !important` as declarations, `;` inside parentheses and quotes
/// (`url(data:…;base64,…)`, `content: ";"`) left alone. Invalid declarations rejected by CSS
/// syntax/color grammars are dropped so earlier fallback declarations survive.
pub fn declarations(text: &str) -> Vec<Declaration> {
    split_slices(text, |c| c == ';')
        .into_iter()
        .filter_map(|declaration| parse_declaration(declaration, true))
        .collect()
}

/// Unchecked declaration parser for at-rule descriptors (`@font-face`, `@property`) whose syntax
/// differs from ordinary style properties.
fn raw_declarations(text: &str) -> Vec<Declaration> {
    split_slices(text, |c| c == ';')
        .into_iter()
        .filter_map(|declaration| parse_declaration(declaration, false))
        .collect()
}

fn parse_declaration(declaration: &str, validate: bool) -> Option<Declaration> {
    let (name, raw_value) = declaration.split_once(':')?;
    let name = name.trim();
    if name.is_empty() || name.starts_with('@') {
        return None;
    }
    let is_custom = name.starts_with("--");
    // `--` alone is kept for CSS itself: no custom property has that name.
    if name == "--" || !super::variables::substitutions_parse(raw_value) {
        return None;
    }
    let name = if is_custom {
        name.to_owned()
    } else {
        name.to_ascii_lowercase()
    };
    let (value, important) = super::split_important(raw_value)?;
    if is_custom {
        return Some(Declaration {
            name,
            value: super::variables::custom_value(value).to_owned(),
            important,
        });
    }
    if value.is_empty() {
        return None;
    }
    if name == "float" && !valid_float_value(value) || validate && !takes(&name, value) {
        return None;
    }
    let own = super::aliases::unaliased(&name);
    Some(Declaration {
        name: if own == name { name } else { own.to_owned() },
        value: value.to_owned(),
        important,
    })
}

/// Whether nothing this engine knows of `property` refuses `value`.
pub(super) fn takes(property: &str, value: &str) -> bool {
    let property = super::aliases::grammar_name(property);
    !matches!(super::color_value::checked(property, value), Some(None))
        && super::grammar::checked(property, value) != Some(false)
}

pub(crate) fn valid_float_value(value: &str) -> bool {
    let trimmed = value.trim();
    trimmed.contains("var(")
        || trimmed.eq_ignore_ascii_case("none")
        || trimmed.eq_ignore_ascii_case("left")
        || trimmed.eq_ignore_ascii_case("right")
        || trimmed.eq_ignore_ascii_case("inline-start")
        || trimmed.eq_ignore_ascii_case("inline-end")
        || trimmed.eq_ignore_ascii_case("inherit")
        || trimmed.eq_ignore_ascii_case("initial")
        || trimmed.eq_ignore_ascii_case("unset")
        || trimmed.eq_ignore_ascii_case("revert")
        || trimmed.eq_ignore_ascii_case("revert-layer")
}

/// The place of a rule that is in no layer: it beats every layer of its importance.
pub(super) const LAYERLESS: u32 = u32::MAX;

/// Enclosing `@scope (<root>) [to (<limit>)]` boundary (CSS Cascading 6).
#[derive(Clone, Debug)]
pub(super) struct ScopeBound {
    pub(super) root: Option<SelectorList>,
    pub(super) root_text: Option<String>,
    pub(super) limit: Option<SelectorList>,
    /// Whether `<scope-end>` explicitly mentions `:scope` or `&` (allowing it to exclude the
    /// scoping root itself rather than only strict descendants).
    pub(super) limit_has_scope: bool,
}

/// A style rule of a sheet, with the media queries and the layer it is in.
#[derive(Clone, Debug)]
pub(super) struct Rule {
    pub(super) selectors: SelectorList,
    pub(super) declarations: Vec<Declaration>,
    pub(super) media: Vec<MediaQuery>,
    /// Enclosing `@container` size queries, outermost first.
    pub(super) containers: Vec<ContainerQuery>,
    /// Enclosing `@scope` boundaries, outermost first.
    pub(super) scopes: Vec<ScopeBound>,
    /// Whether this rule is inside a `@starting-style` block.
    pub(super) starting: bool,
    /// The `@layer` it is in, as a place in its sheet's [`Sheet::layers`]; [`LAYERLESS`] when it
    /// is in none.
    pub(super) layer: u32,
    hints: SelectorHints,
    pub(super) declaration_hints: super::styler::DeclarationHints,
}

// 单选择器的规则直接保存匹配提示，避免每条规则为两个平行数组分别分配内存。
#[derive(Clone, Debug)]
enum SelectorHints {
    One(SelectorHint),
    Group(Box<[SelectorHint]>),
}

#[derive(Clone, Debug)]
pub(super) struct SelectorHint {
    pub(super) pointer: bool,
    pub(super) local_key_only: bool,
    pub(super) required: Vec<u64>,
}

// 选择器和声明的标记仅占用原有对齐空隙，避免增加每条解析规则的常驻内存。
#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(size_of::<SelectorHint>() <= 32);
    assert!(size_of::<Rule>() <= 160);
};

impl Rule {
    pub(super) fn hints(&self) -> &[SelectorHint] {
        match &self.hints {
            SelectorHints::One(hint) => std::slice::from_ref(hint),
            SelectorHints::Group(hints) => hints,
        }
    }
}

/// A CSS `@property` (CSS Properties and Values API 1) registration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RegisteredProperty {
    pub name: String,
    pub syntax: String,
    pub inherits: bool,
    pub initial_value: Option<String>,
}

/// A `@font-face` rule: one face of a family, and where its font comes from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FontFaceRule {
    /// Its valid descriptors by lower-case name: `font-family`, `src`, `unicode-range`…
    descriptors: Vec<(String, String)>,
    /// Index of the enclosing `@layer` inside its stylesheet, or [`LAYERLESS`] when unlayered.
    layer: u32,
}

impl FontFaceRule {
    /// The rule whose body is `body`; `None` without a family or a source, which make no face.
    fn parse(body: &str, layer: u32) -> Option<Self> {
        let descriptors: Vec<(String, String)> = raw_declarations(body)
            .into_iter()
            .filter_map(|d| {
                let name = d.name.to_ascii_lowercase();
                let value = crate::cssom::font_face_descriptor(&name, &d.value)?;
                Some((name, value))
            })
            .collect();
        let rule = Self { descriptors, layer };
        (rule.descriptor("font-family").is_some() && rule.descriptor("src").is_some())
            .then_some(rule)
    }

    /// The sheet-local `@layer` index of this `@font-face` rule, or [`LAYERLESS`] when unlayered.
    pub(crate) fn layer(&self) -> u32 {
        self.layer
    }

    /// The value of the descriptor `name` (lower case), the last given; `None` when absent or
    /// empty.
    pub fn descriptor(&self, name: &str) -> Option<&str> {
        self.descriptors
            .iter()
            .rev()
            .find(|(given, value)| given == name && !value.is_empty())
            .map(|(_, value)| value.as_str())
    }

    /// Every descriptor, by lower-case name, in the order written.
    pub fn descriptors(&self) -> impl Iterator<Item = (&str, &str)> {
        self.descriptors
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
    }
}

/// One stylesheet: a `<style>`'s text, an adopted sheet, the embedder's own.
#[derive(Clone, Debug, Default)]
pub struct Sheet {
    id: u64,
    /// The address it was fetched from, which its `url()`s are relative to; `None` for one in the
    /// page (a `<style>`, an adopted sheet), whose are relative to the document's.
    base: Option<url::Url>,
    /// Its `@font-face` rules, in order.
    font_faces: Vec<Arc<FontFaceRule>>,
    // 同一份外链表及其缓存副本共用目录；修改 URL 时才分离，规则仍各自写时复制。
    pub(super) rules: Arc<Vec<Arc<Rule>>>,
    /// Every layer it declares, by its full name (`a`, then `a.b`), in the order it declares
    /// them. A layer written without a name is `<n>`, `n` being its number in the sheet.
    pub(super) layers: Vec<String>,
    /// Every `@keyframes` it declares, by name.
    pub(super) keyframes: HashMap<String, Arc<Keyframes>>,
    /// Every valid `@property` rule declared in this sheet.
    pub(super) properties: Vec<RegisteredProperty>,
    /// Parent element of the owning `<style>` element for implicit `@scope { ... }` rules.
    scope_root: Option<NodeId>,
    /// The text it was read from, comments and all: what the CSSOM shows.
    source: Arc<str>,
}

/// 一个浏览器 Profile 的外链样式表解析结果。仅由调用方确认可共享的网络原文使用。
/// 缓存不保存元素、CSSOM、媒体匹配结果或请求权限。
#[derive(Clone, Default)]
pub struct LinkSheetCache(Arc<Mutex<Vec<CachedLink>>>);

struct CachedLink {
    origin: Box<str>,
    sheet: Arc<Sheet>,
    units: usize,
}

impl CachedLink {
    fn matches(&self, origin: &str, url: &url::Url) -> bool {
        &*self.origin == origin && self.sheet.base() == Some(url)
    }

    // 除源文本外再限制解析后的规模，避免密集的小规则、嵌套展开或大量声明占满内存。
    fn units(sheet: &Sheet, expanded_bytes: usize) -> usize {
        let cost = |d: &Declaration| 1 + (d.name.len() + d.value.len()) / 64;
        let layers = sheet
            .layers
            .iter()
            .map(|name| 1 + name.len() / 64)
            .sum::<usize>();
        // 展开后的短选择器也会为类名、伪类及其参数分配独立对象，按更高密度计费。
        let mut units =
            expanded_bytes.div_ceil(8) + sheet.rules.len() + layers + sheet.properties.len();
        for rule in sheet.rules.iter() {
            // 作用域边界会深拷贝根与限制选择器，无法仅凭条件数量估算。
            if !rule.scopes.is_empty() || units > LinkSheetCache::MAX_UNITS {
                return LinkSheetCache::MAX_UNITS + 1;
            }
            units += rule.declarations.iter().map(cost).sum::<usize>();
            for query in &rule.media {
                units += 1 + query.text().len() / 64;
            }
            for query in &rule.containers {
                let name = query.name.as_deref().map_or(0, str::len);
                units += 1 + (name + query.condition.len()) / 64;
            }
            for selector in &rule.selectors.0 {
                units += selector.parts.len();
            }
        }
        for frames in sheet.keyframes.values() {
            units += 1 + frames.declarations().map(cost).sum::<usize>();
        }
        for face in &sheet.font_faces {
            units += 1;
            for (name, value) in &face.descriptors {
                units += 1 + (name.len() + value.len()) / 64;
            }
        }
        units
    }
}

impl LinkSheetCache {
    const MAX_ENTRIES: usize = 32;
    const MAX_TEXT: usize = 3 * 1024 * 1024;
    const MAX_SINGLE: usize = 1024 * 1024;
    const MAX_UNITS: usize = 128 * 1024;

    pub(crate) fn parse(&self, origin: &str, url: &url::Url, text: Arc<str>) -> Sheet {
        if text.is_empty()
            || text.len() > Self::MAX_SINGLE
            || origin.len() > 8192
            || url.as_str().len() > 8192
            || !matches!(url.scheme(), "http" | "https")
            || !url::Url::parse(origin).is_ok_and(|u| {
                matches!(u.scheme(), "http" | "https") && u.origin().ascii_serialization() == origin
            })
        {
            return Sheet::from_link(text, url.clone());
        }

        // 每个来源和最终响应地址只保留一个版本。锁外核对全文，不能用 URL 或哈希替代。
        let candidate = {
            let entries = self.0.lock().unwrap_or_else(|e| e.into_inner());
            entries
                .iter()
                .find(|e| e.matches(origin, url))
                .map(|e| Arc::clone(&e.sheet))
        };
        if let Some(template) = candidate
            && template.source() == text.as_ref()
        {
            {
                let mut entries = self.0.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(at) = entries
                    .iter()
                    .position(|e| Arc::ptr_eq(&e.sheet, &template))
                {
                    entries[..=at].rotate_right(1);
                }
            }
            // 文档各自拥有样式表版本；只共享不可变的规则和文本。
            let mut sheet = (*template).clone();
            sheet.id = NEXT_SHEET_ID.fetch_add(1, Ordering::Relaxed);
            return sheet;
        }

        let (sheet, expanded_bytes) = Sheet::read_link(text, url.clone());
        if let Some(units) = expanded_bytes
            .map(|bytes| CachedLink::units(&sheet, bytes))
            .filter(|&units| units <= Self::MAX_UNITS)
        {
            self.insert(CachedLink {
                origin: origin.into(),
                sheet: Arc::new(sheet.clone()),
                units,
            });
        }
        sheet
    }

    fn insert(&self, entry: CachedLink) {
        let mut entries = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let replaced = entries
            .iter()
            .position(|e| e.origin == entry.origin && e.sheet.base() == entry.sheet.base())
            .map(|at| entries.remove(at));
        entries.insert(0, entry);
        let (mut text, mut units) = (0, 0);
        let keep = entries
            .iter()
            .take(Self::MAX_ENTRIES)
            .take_while(|e| {
                text += e.sheet.source().len();
                units += e.units;
                text <= Self::MAX_TEXT && units <= Self::MAX_UNITS
            })
            .count();
        let evicted = entries.split_off(keep);
        // 大表析构可能逐条释放规则，不能阻塞其他标签页。
        drop(entries);
        drop((replaced, evicted));
    }
}

impl Sheet {
    pub fn parse(text: &str) -> Self {
        Self::imported(text, &ImportScope::default())
    }

    /// Reads the user agent's own sheet, which may use values no page can (`-internal-center`).
    pub(crate) fn of_user_agent(text: &str) -> Self {
        let parser = SheetParser {
            is_user_agent: true,
            ..SheetParser::default()
        };
        Self::read(text.into(), &ImportScope::default(), parser).0
    }

    /// Reads a sheet an `@import` brought, with what that puts around its rules.
    pub(crate) fn imported(text: &str, scope: &ImportScope) -> Self {
        Self::read(text.into(), scope, SheetParser::default()).0
    }

    pub(crate) fn from_link(source: Arc<str>, url: url::Url) -> Self {
        Self::read_link(source, url).0
    }

    fn read_link(source: Arc<str>, url: url::Url) -> (Self, Option<usize>) {
        let (sheet, bytes) = Self::read(source, &ImportScope::default(), SheetParser::default());
        (sheet.with_base(url), bytes)
    }

    fn read(
        source: Arc<str>,
        scope: &ImportScope,
        mut parser: SheetParser,
    ) -> (Self, Option<usize>) {
        let trimmed = source.trim();
        let unwrapped = trimmed
            .strip_prefix("<![CDATA[")
            .and_then(|s| s.strip_suffix("]]>"))
            .unwrap_or(&source);
        for layer in &scope.before {
            parser.declare(layer);
        }
        if let Some(layer) = scope.path.strip_suffix('.') {
            parser.declare(layer);
        }
        for imported_scope in &scope.scopes {
            if imported_scope.is_empty() {
                parser.scopes.push(ScopeBound {
                    root: None,
                    root_text: None,
                    limit: None,
                    limit_has_scope: false,
                });
                continue;
            }
            let outer_root = parser
                .scopes
                .last()
                .and_then(|bound| bound.root_text.as_deref());
            if let Some(bound) =
                parse_scope_prelude(imported_scope, !parser.scopes.is_empty(), outer_root, None)
            {
                parser.scopes.push(bound);
            }
        }
        let cleaned;
        let text = if unwrapped.contains("/*") {
            cleaned = strip_comments(unwrapped);
            &cleaned
        } else {
            unwrapped
        };
        parser.block(text, &scope.media, &scope.path);
        // 命名空间 URI 会复制到匹配的属性选择器中，未计量时不跨文档保留。
        let bytes = parser
            .namespaces
            .is_empty()
            .then_some(parser.expanded_bytes);
        let sheet = Self {
            id: NEXT_SHEET_ID.fetch_add(1, Ordering::Relaxed),
            base: None,
            font_faces: parser.font_faces,
            rules: Arc::new(parser.rules),
            layers: parser.layers,
            keyframes: parser.keyframes,
            properties: parser.properties,
            scope_root: None,
            source,
        };
        (sheet, bytes)
    }

    /// Sets the owning `<style>` element's parent node for implicit `@scope` rules.
    pub(crate) fn set_scope_root(&mut self, root: Option<NodeId>) {
        self.scope_root = root;
    }

    /// The owning `<style>` element's parent node for implicit `@scope` rules, if any.
    pub(crate) fn scope_root(&self) -> Option<NodeId> {
        self.scope_root
    }

    /// The sheet as fetched from `url`, which its `url()`s are relative to: those of its
    /// declarations are resolved here, since past the cascade nothing tells whose a value was
    /// (CSS Values 4 §4.5.1). A custom property's stay as written, being only text until it is
    /// used.
    pub(crate) fn with_base(mut self, url: url::Url) -> Self {
        for rule in Arc::make_mut(&mut self.rules) {
            if rule.declarations.iter().any(names_address) {
                let rule = Arc::make_mut(rule);
                resolve_addresses(&mut rule.declarations, &url);
                // URL 改写也会改变声明文本，旧标记不能跨改写复用。
                rule.declaration_hints = Default::default();
            }
        }
        for frames in self.keyframes.values_mut() {
            if frames.declarations().any(names_address) {
                for declarations in Arc::make_mut(frames).declarations_mut() {
                    resolve_addresses(declarations, &url);
                }
            }
        }
        self.base = Some(url);
        self
    }

    /// The address its `url()`s are relative to, when it is not the document's.
    pub(crate) fn base(&self) -> Option<&url::Url> {
        self.base.as_ref()
    }

    /// Its `@font-face` rules, in order.
    pub(crate) fn font_faces(&self) -> &[Arc<FontFaceRule>] {
        &self.font_faces
    }

    pub(crate) fn id(&self) -> u64 {
        self.id
    }

    pub fn source(&self) -> &str {
        &self.source
    }

    pub(crate) fn shared_source(&self) -> Arc<str> {
        Arc::clone(&self.source)
    }

    pub fn len(&self) -> usize {
        self.rules.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    /// Whether this sheet contributes any rules, layers, `@keyframes` or `@property` to the cascade.
    pub(crate) fn has_effect(&self) -> bool {
        !self.rules.is_empty()
            || !self.keyframes.is_empty()
            || !self.layers.is_empty()
            || !self.properties.is_empty()
    }

    /// 只处理有主体键的小型普通外链。全局定义、导入和无法圈定的目标走完整级联。
    pub(crate) fn append_targets(&self) -> Option<SheetTargets> {
        if self.rules.is_empty()
            || self.rules.len() > 64
            || !self.font_faces.is_empty()
            || !self.layers.is_empty()
            || !self.properties.is_empty()
            || !self.keyframes.is_empty()
            || self.scope_root().is_some()
            || self.source().contains('@')
        {
            return None;
        }
        let mut targets = SheetTargets::default();
        let mut remaining = 64usize;
        for rule in self.rules.iter() {
            remaining = remaining.checked_sub(rule.selectors.0.len())?;
            collect_targeted_rule(rule, &mut targets)?;
        }
        Some(targets)
    }

    /// If replacing `self` with `other` in place can only affect elements matching a bounded set of
    /// subject IDs or classes, returns those keys so the caller can restyle only matching elements
    /// instead of clearing the whole document's cascade. Returns `None` to fall back to full restyle.
    pub(crate) fn targeted_diff(&self, other: &Sheet) -> Option<SheetTargets> {
        const MAX_TARGETED_RULES: usize = 64;
        if self.rules.is_empty()
            || other.rules.is_empty()
            || self.rules.len() + other.rules.len() > MAX_TARGETED_RULES
            || self.font_faces != other.font_faces
            || self.layers != other.layers
            || self.properties != other.properties
            || !self.keyframes.is_empty()
            || !other.keyframes.is_empty()
        {
            return None;
        }
        let mut targets = SheetTargets::default();
        for rule in self.rules.iter().chain(other.rules.iter()) {
            collect_targeted_rule(rule, &mut targets)?;
        }
        Some(targets)
    }
}

/// Subject IDs and classes bounding a small stylesheet edit or media query change.
#[derive(Default)]
pub(crate) struct SheetTargets {
    pub(crate) ids: Vec<String>,
    pub(crate) classes: Vec<String>,
}

pub(super) fn collect_targeted_rule(rule: &Rule, targets: &mut SheetTargets) -> Option<()> {
    if !rule.containers.is_empty() || !rule.scopes.is_empty() || rule.starting {
        return None;
    }
    for decl in &rule.declarations {
        if says_revert(decl)
            || matches!(
                decl.name.as_str(),
                "animation-timeline"
                    | "scroll-timeline"
                    | "scroll-timeline-name"
                    | "view-timeline"
                    | "view-timeline-name"
                    | "counter-reset"
                    | "counter-increment"
                    | "counter-set"
                    | "quotes"
            )
        {
            return None;
        }
    }
    for selector in &rule.selectors.0 {
        match selector.targeted_subject_key()? {
            TargetedKey::Id(id) => {
                if !targets.ids.iter().any(|existing| existing == id) {
                    targets.ids.push(id.to_owned());
                }
            }
            TargetedKey::Class(class) => {
                if !targets.classes.iter().any(|existing| existing == class) {
                    targets.classes.push(class.to_owned());
                }
            }
        }
    }
    Some(())
}

/// @import 只能出现在样式表开头的语句区。遇到选择器或规则块就停止，
/// 避免为每个外链样式表再次切分全部规则。语句内部有注释时由完整解析器
/// 处理分隔符，以免把注释中的分号或花括号当成边界。
pub(super) fn leading_statements(mut rest: &str) -> Vec<String> {
    let mut out = Vec::new();
    loop {
        rest = rest.trim_start();
        if let Some(comment) = rest.strip_prefix("/*") {
            let Some((_, after)) = comment.split_once("*/") else {
                break;
            };
            rest = after;
            continue;
        }
        if !rest.starts_with('@') {
            break;
        }
        let stop = next_body_stop(rest);
        let end = stop.map_or(rest.len(), |(i, _)| i);
        if rest[..end].contains("/*") || stop.is_none() {
            // 末尾的 @import 可以省略分号。
            out.extend(split_rules(&format!("{rest}\n;")));
            break;
        }
        if !matches!(stop, Some((_, b';'))) {
            break;
        }
        out.push(rest[..=end].to_owned());
        rest = &rest[end + 1..];
    }
    out
}

/// The top-level rules of a stylesheet as their own texts: what a CSSOM's `cssRules` lists.
pub fn split_rules(css: &str) -> Vec<String> {
    let text = strip_comments(css);
    let mut out = Vec::new();
    let mut rest = text.as_str();
    loop {
        let trimmed = rest.trim_start();
        if trimmed.is_empty() {
            break;
        }
        // A statement at-rule: `@import …;`, `@charset …;`.
        if trimmed.starts_with('@')
            && let Some((semi, b';')) = next_body_stop(trimmed)
        {
            out.push(trimmed[..=semi].trim().to_owned());
            rest = &trimmed[semi + 1..];
            continue;
        }
        let Some(open) = trimmed.find('{') else { break };
        let close = matching_brace(trimmed, open).unwrap_or(trimmed.len() - 1);
        out.push(trimmed[..=close.min(trimmed.len() - 1)].trim().to_owned());
        rest = trimmed.get(close + 1..).unwrap_or("");
    }
    out
}

/// A sheet read rule by rule, keeping the layers it declares in the order it meets them.
#[derive(Default)]
struct SheetParser {
    /// 嵌套规则实际保留的展开选择器长度。仅解析时使用，不在规则上增加字段。
    expanded_bytes: usize,
    rules: Vec<Arc<Rule>>,
    layers: Vec<String>,
    keyframes: HashMap<String, Arc<Keyframes>>,
    properties: Vec<RegisteredProperty>,
    font_faces: Vec<Arc<FontFaceRule>>,
    containers: Vec<ContainerQuery>,
    scopes: Vec<ScopeBound>,
    namespaces: HashMap<String, String>,
    starting_depth: usize,
    anonymous: usize,
    is_user_agent: bool,
}

impl SheetParser {
    /// Reads the rules of `text`, which is inside the media queries `media` and the layer
    /// `path` (`"a.b."`, a prefix of the names of what is inside it).
    fn block(&mut self, text: &str, media: &[MediaQuery], path: &str) {
        let mut rest = text;
        loop {
            let trimmed = rest.trim_start();
            if trimmed.is_empty() {
                break;
            }
            if let Some(end) = self.statement(trimmed, path) {
                rest = &trimmed[end + 1..];
                continue;
            }
            let Some(open) = trimmed.find('{') else { break };
            let prelude = trimmed[..open].trim();
            let close = matching_brace(trimmed, open).unwrap_or(trimmed.len());
            let body = &trimmed[open + 1..close.min(trimmed.len())];
            match prelude.strip_prefix('@') {
                Some(at_rule) => self.at_rule(at_rule, body, media, path),
                None => self.style_rule(prelude, body, media, path),
            }
            rest = trimmed.get(close + 1..).unwrap_or("");
        }
    }

    /// A statement at-rule, which ends at its `;`: `@layer a, b;` names layers without rules, as
    /// `@import … layer(a);` does; the rest are dropped. Answers where the `;` is, `None` when `text` does
    /// not start with one.
    fn statement(&mut self, text: &str, path: &str) -> Option<usize> {
        if !text.starts_with('@') {
            return None;
        }
        let (semi, b';') = next_body_stop(text)? else {
            return None;
        };
        let (name, names) = at_rule_parts(&text[1..semi]);
        if name.eq_ignore_ascii_case("layer") {
            for name in split_outside(names, ',') {
                let name = name.trim();
                if !name.is_empty() {
                    self.declare(&format!("{path}{name}"));
                }
            }
        } else if name.eq_ignore_ascii_case("import") {
            if let Some(layer) = super::import::named_layer(names) {
                self.declare(&format!("{path}{layer}"));
            }
        } else if name.eq_ignore_ascii_case("namespace") {
            let mut parts = names.split_whitespace();
            if let (Some(prefix), Some(raw_uri)) = (parts.next(), parts.next())
                && parts.next().is_none()
            {
                let uri = raw_uri
                    .strip_prefix("url(")
                    .and_then(|s| s.strip_suffix(')'))
                    .unwrap_or(raw_uri)
                    .trim()
                    .trim_matches(['"', '\''])
                    .to_owned();
                self.namespaces.insert(prefix.to_owned(), uri);
            }
        }
        Some(semi)
    }

    fn at_rule(&mut self, at_rule: &str, body: &str, media: &[MediaQuery], path: &str) {
        let (name, condition) = at_rule_parts(at_rule);
        match name.to_ascii_lowercase().as_str() {
            "media" => {
                let mut inner = media.to_vec();
                inner.push(MediaQuery::new(condition));
                self.block(body, &inner, path);
            }
            "layer" => {
                let named = condition.trim();
                let name = if named.is_empty() {
                    self.anonymous += 1;
                    format!("<{}>", self.anonymous)
                } else {
                    named.to_owned()
                };
                let inside = format!("{path}{name}");
                self.declare(&inside);
                self.block(body, media, &format!("{inside}."));
            }
            "keyframes" | "-webkit-keyframes" => {
                let name = condition.trim().trim_matches(['"', '\'']);
                if !name.is_empty() {
                    self.keyframes
                        .insert(name.to_owned(), Arc::new(Keyframes::parse(body)));
                }
            }
            "property" => {
                if let Some(reg) = parse_at_property(condition, body) {
                    self.properties.push(reg);
                }
            }
            // A face is the page's whatever media it is under: it loads only when text uses it.
            "font-face" => {
                let layer = match path.strip_suffix('.') {
                    Some(name) => self.declare(name),
                    None => LAYERLESS,
                };
                if let Some(rule) = FontFaceRule::parse(body, layer) {
                    self.font_faces.push(Arc::new(rule));
                }
            }
            "container" => {
                self.containers.push(ContainerQuery::parse(condition));
                self.block(body, media, path);
                self.containers.pop();
            }
            "scope" => {
                let outer_root_text = self.scopes.last().and_then(|s| s.root_text.as_deref());
                if let Some(bound) =
                    parse_scope_prelude(condition, !self.scopes.is_empty(), outer_root_text, None)
                {
                    self.scopes.push(bound);
                    self.block(body, media, path);
                    self.scopes.pop();
                }
            }
            "starting-style" => {
                self.starting_depth += 1;
                self.block(body, media, path);
                self.starting_depth -= 1;
            }
            "supports" if supports::evaluate(condition) => self.block(body, media, path),
            "document" | "-moz-document" => self.block(body, media, path),
            _ => {}
        }
    }

    fn style_rule(&mut self, prelude: &str, body: &str, media: &[MediaQuery], path: &str) {
        let scoped_prelude = if self.scopes.is_empty() {
            None
        } else {
            expand_scoped_selector(
                prelude,
                self.scopes.last().and_then(|s| s.root_text.as_deref()),
            )
        };
        let effective_prelude = scoped_prelude.as_deref().unwrap_or(prelude);
        let Ok(mut selectors) = SelectorList::parse(effective_prelude) else {
            return;
        };
        if !selectors.resolve_namespaces(&self.namespaces) {
            return;
        }
        if !body.contains('{') {
            let declarations = if self.is_user_agent {
                raw_declarations(body)
            } else {
                declarations(body)
            };
            self.push_rule(selectors, declarations, media, path);
            return;
        }
        self.parse_style_body(effective_prelude, &selectors, body, media, path, 0);
    }

    fn push_rule(
        &mut self,
        selectors: SelectorList,
        declarations: Vec<Declaration>,
        media: &[MediaQuery],
        path: &str,
    ) {
        let hint = |selector: &super::selector::Selector| SelectorHint {
            pointer: selector.says(&|p| matches!(p, Pseudo::Hover | Pseudo::Active)),
            required: selector.ancestor_tokens(),
            local_key_only: selector.local_key_only(),
        };
        let hints = match selectors.0.as_slice() {
            [only] => SelectorHints::One(hint(only)),
            group => SelectorHints::Group(group.iter().map(hint).collect()),
        };
        let layer = match path.strip_suffix('.') {
            Some(name) => self.declare(name),
            None => LAYERLESS,
        };
        self.rules.push(Arc::new(Rule {
            selectors,
            declarations,
            media: media.to_vec(),
            containers: self.containers.clone(),
            scopes: self.scopes.clone(),
            starting: self.starting_depth > 0,
            layer,
            hints,
            declaration_hints: Default::default(),
        }));
    }

    fn parse_style_body(
        &mut self,
        parent: &str,
        selectors: &SelectorList,
        body: &str,
        media: &[MediaQuery],
        path: &str,
        depth: usize,
    ) {
        if depth >= 32 {
            return;
        }
        let mut pending = Vec::new();
        let mut had_nested = false;
        let mut rest = body;
        while !rest.trim().is_empty() {
            match next_body_stop(rest) {
                Some((at, b';')) => {
                    let item = rest[..at].trim();
                    if let Some(decl) = parse_declaration(item, true) {
                        pending.push(decl);
                    }
                    rest = &rest[at + 1..];
                }
                Some((open, b'{')) => {
                    if !pending.is_empty() {
                        self.expanded_bytes = self.expanded_bytes.saturating_add(parent.len());
                        self.push_rule(
                            selectors.clone(),
                            std::mem::take(&mut pending),
                            media,
                            path,
                        );
                    }
                    had_nested = true;
                    let prelude = rest[..open].trim();
                    let close = matching_brace(rest, open).unwrap_or(rest.len());
                    let inner = &rest[open + 1..close.min(rest.len())];
                    if let Some(at_rule) = prelude.strip_prefix('@') {
                        self.nested_at_rule(at_rule, inner, parent, selectors, media, path, depth);
                    } else if !prelude.is_empty() {
                        let expanded = expand_nested_selector(parent, prelude);
                        if let Ok(nested_sel) = SelectorList::parse(&expanded) {
                            if !inner.contains('{') {
                                self.expanded_bytes =
                                    self.expanded_bytes.saturating_add(expanded.len());
                                self.push_rule(nested_sel, declarations(inner), media, path);
                            } else {
                                self.parse_style_body(
                                    &expanded,
                                    &nested_sel,
                                    inner,
                                    media,
                                    path,
                                    depth + 1,
                                );
                            }
                        }
                    }
                    rest = rest.get(close + 1..).unwrap_or("");
                }
                _ => {
                    if let Some(decl) = parse_declaration(rest.trim(), true) {
                        pending.push(decl);
                    }
                    break;
                }
            }
        }
        if !pending.is_empty() || !had_nested {
            self.expanded_bytes = self.expanded_bytes.saturating_add(parent.len());
            self.push_rule(selectors.clone(), pending, media, path);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn nested_at_rule(
        &mut self,
        at_rule: &str,
        body: &str,
        parent: &str,
        selectors: &SelectorList,
        media: &[MediaQuery],
        path: &str,
        depth: usize,
    ) {
        let (name, condition) = at_rule_parts(at_rule);
        match name.to_ascii_lowercase().as_str() {
            "media" => {
                let mut inner = media.to_vec();
                inner.push(MediaQuery::new(condition));
                self.parse_style_body(parent, selectors, body, &inner, path, depth + 1);
            }
            "supports" if supports::evaluate(condition) => {
                self.parse_style_body(parent, selectors, body, media, path, depth + 1);
            }
            "container" => {
                self.containers.push(ContainerQuery::parse(condition));
                self.parse_style_body(parent, selectors, body, media, path, depth + 1);
                self.containers.pop();
            }
            "layer" => {
                let named = condition.trim();
                let name = if named.is_empty() {
                    self.anonymous += 1;
                    format!("<{}>", self.anonymous)
                } else {
                    named.to_owned()
                };
                let inside = format!("{path}{name}");
                self.declare(&inside);
                self.parse_style_body(
                    parent,
                    selectors,
                    body,
                    media,
                    &format!("{inside}."),
                    depth + 1,
                );
            }
            "keyframes" | "-webkit-keyframes" => {
                let name = condition.trim().trim_matches(['"', '\'']);
                if !name.is_empty() {
                    self.keyframes
                        .insert(name.to_owned(), Arc::new(Keyframes::parse(body)));
                }
            }
            "scope" => {
                let outer_root_text = self.scopes.last().and_then(|s| s.root_text.as_deref());
                if let Some(bound) = parse_scope_prelude(
                    condition,
                    !self.scopes.is_empty(),
                    outer_root_text,
                    Some(parent),
                ) {
                    self.scopes.push(bound);
                    self.parse_style_body(parent, selectors, body, media, path, depth + 1);
                    self.scopes.pop();
                }
            }
            "starting-style" => {
                self.starting_depth += 1;
                self.parse_style_body(parent, selectors, body, media, path, depth + 1);
                self.starting_depth -= 1;
            }
            "document" | "-moz-document" => {
                self.parse_style_body(parent, selectors, body, media, path, depth + 1);
            }
            _ => {}
        }
    }

    /// The place of the layer `name` (`"a.b"`) among the sheet's, declared now when nothing
    /// declared it before. `a.b` declares `a` too, before it: a layer is declared with
    /// everything it is inside.
    fn declare(&mut self, name: &str) -> u32 {
        let mut place = LAYERLESS;
        for (at, _) in name.match_indices('.').chain([(name.len(), "")]) {
            let prefix = &name[..at];
            place = match self.layers.iter().position(|layer| layer == prefix) {
                Some(found) => found as u32,
                None => {
                    self.layers.push(prefix.to_owned());
                    self.layers.len() as u32 - 1
                }
            };
        }
        place
    }
}

/// An at-rule's name and what follows it: `layer a, b` is `("layer", " a, b")`.
fn at_rule_parts(at_rule: &str) -> (&str, &str) {
    let end = at_rule
        .find(|c: char| c.is_whitespace() || c == '(')
        .unwrap_or(at_rule.len());
    (&at_rule[..end], &at_rule[end..])
}

/// Expands `&` and leading relative combinators (`>`, `+`, `~`) inside a `@scope` style rule.
fn expand_scoped_selector(prelude: &str, root_text: Option<&str>) -> Option<String> {
    let scope_ref = match root_text {
        Some(root) if !root.is_empty() => format!(":where(:scope):is({root})"),
        _ => ":scope".to_owned(),
    };
    let mut changed = false;
    let mut out = Vec::new();
    for raw in split_slices(prelude, |c| c == ',') {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(replaced) = replace_ampersand(trimmed, &scope_ref) {
            changed = true;
            out.push(replaced);
        } else if trimmed.starts_with(['>', '+', '~']) {
            changed = true;
            out.push(format!(":where(:scope) {trimmed}"));
        } else {
            out.push(trimmed.to_owned());
        }
    }
    changed.then(|| out.join(", "))
}

/// Normalizes a relative selector list inside `<scope-end>` (or nested `<scope-start>`): replaces
/// `&` with `amp_ref` (`:scope` or enclosing style rule), prepends `:scope ` before leading
/// combinators (`>`, `+`, `~`), and reports whether any branch explicitly referenced `:scope`/`&`.
fn normalize_scope_selector(
    raw: &str,
    amp_ref: &str,
    allow_leading_comb: bool,
) -> Option<(String, bool)> {
    let mut has_scope = false;
    let mut parts = Vec::new();
    if raw.trim_end().ends_with(',') {
        return None;
    }
    for item in split_slices(raw, |c| c == ',') {
        let trimmed = item.trim();
        if trimmed.is_empty() {
            return None;
        }
        let mut sel = if let Some(replaced) = replace_ampersand(trimmed, amp_ref) {
            has_scope = true;
            replaced
        } else {
            trimmed.to_owned()
        };
        if sel.to_ascii_lowercase().contains(":scope") {
            has_scope = true;
        }
        if allow_leading_comb && sel.starts_with(['>', '+', '~']) {
            sel = format!(":scope {sel}");
        }
        parts.push(sel);
    }
    Some((parts.join(", "), has_scope))
}

pub(crate) fn scope_selector(
    raw: &str,
    amp_ref: &str,
    relative: bool,
) -> Option<(SelectorList, String, bool)> {
    let (normalized, has_scope) = normalize_scope_selector(raw, amp_ref, relative)?;
    let list = SelectorList::parse(&normalized).ok()?;
    if list
        .0
        .iter()
        .any(|selector| selector.subject().is_pseudo_element())
    {
        return None;
    }
    Some((list, normalized, has_scope))
}

/// Parses `@scope [(<root>)] [to (<limit>)]` prelude, supporting `&` and implicit `:scope` in
/// `<scope-end>` and nested `<scope-start>`.
fn parse_scope_prelude(
    prelude: &str,
    outer_scope: bool,
    outer_root_text: Option<&str>,
    parent_sel: Option<&str>,
) -> Option<ScopeBound> {
    let mut rest = prelude.trim();
    if rest.is_empty() {
        return Some(ScopeBound {
            root: None,
            root_text: None,
            limit: None,
            limit_has_scope: false,
        });
    }
    let (root, root_text) = if rest.starts_with('(') {
        let close = super::syntax::matching_parenthesis(rest, 0)?;
        let inner = rest[1..close].trim();
        let amp_ref = match parent_sel {
            Some(p) => format!(":is({p})"),
            None => ":scope".to_owned(),
        };
        let (parsed, normalized, _) =
            scope_selector(inner, &amp_ref, outer_scope || parent_sel.is_some())?;
        // For `&` expansion inside this scope's style rules, resolve any outer `:scope` reference
        // against the outer scope's root selector text so `:scope` is not re-bound to the inner root.
        let rule_root_text = if normalized.to_ascii_lowercase().contains(":scope") {
            match outer_root_text {
                Some(outer) => {
                    let (resolved, _) =
                        normalize_scope_selector(inner, &format!(":is({outer})"), false)?;
                    if resolved.to_ascii_lowercase().contains(":scope")
                        || resolved.starts_with(['>', '+', '~'])
                    {
                        None
                    } else {
                        Some(resolved)
                    }
                }
                None => None,
            }
        } else {
            Some(normalized)
        };
        rest = rest[close + 1..].trim();
        (Some(parsed), rule_root_text)
    } else {
        (None, None)
    };
    if rest.is_empty() {
        return Some(ScopeBound {
            root,
            root_text,
            limit: None,
            limit_has_scope: false,
        });
    }
    let after_to = rest
        .get(..2)
        .filter(|prefix| prefix.eq_ignore_ascii_case("to"))
        .and_then(|_| {
            let tail = &rest[2..];
            tail.starts_with(|c: char| c.is_whitespace() || c == '(')
                .then(|| tail.trim_start())
        })?;
    if !after_to.starts_with('(') {
        return None;
    }
    let close = super::syntax::matching_parenthesis(after_to, 0)?;
    if !after_to[close + 1..].trim().is_empty() {
        return None;
    }
    let limit_raw = after_to[1..close].trim();
    let (limit, _, limit_has_scope) = scope_selector(limit_raw, ":scope", true)?;
    Some(ScopeBound {
        root,
        root_text,
        limit: Some(limit),
        limit_has_scope,
    })
}

pub(crate) fn valid_import_scope(prelude: &str) -> bool {
    parse_scope_prelude(prelude, false, None, None).is_some()
}

/// Finds the first top-level `;` or `{` outside strings, parentheses, brackets and escapes.
fn next_body_stop(text: &str) -> Option<(usize, u8)> {
    let mut depth = 0i32;
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for (at, c) in text.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match (quote, c) {
            (_, '\\') => escaped = true,
            (Some(q), c) if c == q => quote = None,
            (Some(_), _) => {}
            (None, '"' | '\'') => quote = Some(c),
            (None, '(' | '[') => depth += 1,
            (None, ')' | ']') => depth = (depth - 1).max(0),
            (None, ';') if depth == 0 => return Some((at, b';')),
            (None, '{') if depth == 0 => return Some((at, b'{')),
            _ => {}
        }
    }
    None
}

/// Desugars a nested selector (`& > #child`, `.inner`, `&:hover`) against its parent selector list.
fn expand_nested_selector(parent: &str, child: &str) -> String {
    let parent_trimmed = parent.trim();
    let parents: Vec<&str> = split_slices(parent_trimmed, |c| c == ',')
        .into_iter()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    let children: Vec<&str> = split_slices(child.trim(), |c| c == ',')
        .into_iter()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    let has_pseudo_element = parent_trimmed.contains("::");
    let simple_single = parents.len() == 1
        && !has_pseudo_element
        && !parents[0].contains(|c: char| c.is_whitespace() || matches!(c, '>' | '+' | '~'));

    let mut out = Vec::new();
    if has_pseudo_element {
        for p in &parents {
            for c in &children {
                match replace_ampersand(c, p) {
                    Some(s) => out.push(s),
                    None => out.push(format!("{p} {c}")),
                }
            }
        }
    } else {
        let parent_ref = if simple_single {
            parents[0].to_owned()
        } else {
            format!(":is({parent_trimmed})")
        };
        for c in &children {
            match replace_ampersand(c, &parent_ref) {
                Some(s) => out.push(s),
                None => out.push(format!("{parent_ref} {c}")),
            }
        }
    }
    out.join(", ")
}

/// Replaces bare `&` tokens (outside strings, brackets and escapes) with `replacement`.
fn replace_ampersand(selector: &str, replacement: &str) -> Option<String> {
    let mut out = String::with_capacity(selector.len() + replacement.len());
    let mut replaced = false;
    let mut bracket = 0usize;
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for c in selector.chars() {
        if escaped {
            out.push(c);
            escaped = false;
            continue;
        }
        match (quote, c) {
            (_, '\\') => {
                out.push(c);
                escaped = true;
            }
            (Some(q), c) if c == q => {
                out.push(c);
                quote = None;
            }
            (Some(_), _) => out.push(c),
            (None, '"' | '\'') => {
                out.push(c);
                quote = Some(c);
            }
            (None, '[') => {
                bracket += 1;
                out.push(c);
            }
            (None, ']') => {
                bracket = bracket.saturating_sub(1);
                out.push(c);
            }
            (None, '&') if bracket == 0 => {
                out.push_str(replacement);
                replaced = true;
            }
            _ => out.push(c),
        }
    }
    replaced.then_some(out)
}

/// Parses an `@property --name { syntax: "..."; inherits: true|false; initial-value: ...; }` rule.
pub(crate) fn parse_at_property(condition: &str, body: &str) -> Option<RegisteredProperty> {
    let name = condition.trim();
    if !name.starts_with("--") || name.len() <= 2 || name.chars().any(char::is_whitespace) {
        return None;
    }
    let mut syntax: Option<String> = None;
    let mut inherits: Option<bool> = None;
    let mut initial_value: Option<String> = None;
    for decl in raw_declarations(body) {
        match decl.name.as_str() {
            "syntax" => {
                let raw = decl.value.trim();
                let unquoted = raw
                    .strip_prefix('"')
                    .and_then(|s| s.strip_suffix('"'))
                    .or_else(|| raw.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))?;
                syntax = Some(unquoted.trim().to_owned());
            }
            "inherits" => match decl.value.trim().to_ascii_lowercase().as_str() {
                "true" => inherits = Some(true),
                "false" => inherits = Some(false),
                _ => return None,
            },
            "initial-value" => {
                initial_value = Some(decl.value.trim().to_owned());
            }
            _ => {}
        }
    }
    let syntax = syntax?;
    let inherits = inherits?;
    if syntax != "*" && initial_value.is_none() {
        return None;
    }
    if let Some(init) = initial_value.as_deref()
        && !matches_property_syntax(&syntax, init)
    {
        return None;
    }
    Some(RegisteredProperty {
        name: name.to_owned(),
        syntax,
        inherits,
        initial_value,
    })
}

/// Basic CSS Properties & Values syntax validation for `@property` values.
pub(super) fn matches_property_syntax(syntax: &str, value: &str) -> bool {
    let syntax = syntax.trim();
    let value = value.trim();
    if syntax == "*" {
        return true;
    }
    if value.is_empty() {
        return false;
    }
    for alt in syntax.split('|') {
        let token = alt.trim().trim_end_matches(['+', '#']);
        if match_single_syntax(token, value) {
            return true;
        }
    }
    false
}

fn match_single_syntax(token: &str, value: &str) -> bool {
    match token {
        "*" => true,
        "<length>" => is_length_value(value),
        "<percentage>" => value
            .strip_suffix('%')
            .is_some_and(|n| n.trim().parse::<f32>().is_ok()),
        "<length-percentage>" => {
            is_length_value(value)
                || value
                    .strip_suffix('%')
                    .is_some_and(|n| n.trim().parse::<f32>().is_ok())
        }
        "<number>" => value.parse::<f32>().is_ok(),
        "<integer>" => value.parse::<i64>().is_ok(),
        "<color>" => super::color::color(value).is_some(),
        "<angle>" => {
            let lower = value.to_ascii_lowercase();
            ["deg", "rad", "grad", "turn"].iter().any(|u| {
                lower
                    .strip_suffix(u)
                    .is_some_and(|n| n.parse::<f32>().is_ok())
            }) || value == "0"
        }
        "<time>" => {
            let lower = value.to_ascii_lowercase();
            ["ms", "s"].iter().any(|u| {
                lower
                    .strip_suffix(u)
                    .is_some_and(|n| n.parse::<f32>().is_ok())
            })
        }
        "<custom-ident>"
        | "<string>"
        | "<url>"
        | "<image>"
        | "<transform-function>"
        | "<transform-list>"
        | "<resolution>" => !value.is_empty(),
        literal => literal.eq_ignore_ascii_case(value),
    }
}

fn is_length_value(value: &str) -> bool {
    let lower = value.trim().to_ascii_lowercase();
    if lower == "0"
        || lower.starts_with("calc(")
        || lower.starts_with("min(")
        || lower.starts_with("max(")
        || lower.starts_with("clamp(")
    {
        return true;
    }
    const UNITS: &[&str] = &[
        "px", "em", "rem", "vw", "vh", "vmin", "vmax", "svw", "svh", "lvw", "lvh", "dvw", "dvh",
        "cm", "mm", "in", "pt", "pc", "q", "ch", "ex", "lh", "rlh", "cqw", "cqh", "cqi", "cqb",
    ];
    UNITS.iter().any(|u| {
        lower
            .strip_suffix(u)
            .is_some_and(|n| !n.is_empty() && n.parse::<f32>().is_ok())
    })
}

#[cfg(test)]
mod link_cache_tests {
    use super::*;

    const ORIGIN: &str = "https://example.org";
    const CSS: &str = ".a { background-image: url(logo.png) }";

    #[test]
    fn rule_hints_preserve_selector_order_and_ancestor_tokens() {
        let sheet = Sheet::parse(
            ".only:hover { color: red } .parent .child, .other:active, #p.tag > span { color: blue }",
        );
        assert!(matches!(sheet.rules[0].hints, SelectorHints::One(_)));
        assert!(sheet.rules[0].hints()[0].pointer);
        let hints = sheet.rules[1].hints();
        assert_eq!(hints.len(), 3);
        assert_eq!(
            hints.iter().map(|h| h.pointer).collect::<Vec<_>>(),
            [false, true, false]
        );
        assert_eq!(
            hints.iter().map(|h| h.required.len()).collect::<Vec<_>>(),
            [1, 0, 2]
        );
    }

    #[test]
    fn linked_declarations_keep_utf8_and_embedded_semicolons() {
        let text = r#"a { content: "汉字;😀"; --x: uRl(raw); background-image: URL(icon.png); }"#;
        let sheet = Sheet::from_link(
            text.into(),
            url::Url::parse("https://cdn.test/a/main.css").unwrap(),
        );
        let fields = &sheet.rules[0].declarations;
        assert_eq!(fields[0].value, r#""汉字;😀""#);
        assert!(!names_address(&fields[1]));
        assert!(fields[2].value.contains("https://cdn.test/a/icon.png"));
        for (value, expected) in [
            ("中文(😀)", false),
            ("var(--a, ImAge-SeT('a.png' 1x))", true),
            ("linear-gradient(red,blue)", false),
            ("x(漢字) UrL(icon.png)", true),
        ] {
            assert_eq!(
                names_address(&Declaration {
                    name: "background-image".into(),
                    value: value.into(),
                    important: false,
                }),
                expected
            );
        }
    }

    #[test]
    fn link_cache_shares_rules_but_not_document_versions_or_mutations() {
        fn shared<T: Send + Sync + Clone>() {}
        shared::<LinkSheetCache>();
        let cache = LinkSheetCache::default();
        let url = url::Url::parse("https://cdn.test/a/main.css").unwrap();
        let mut first = cache.parse(ORIGIN, &url, CSS.into());
        let next = cache.clone().parse(ORIGIN, &url, CSS.into());
        assert_ne!(first.id(), next.id());
        assert!(Arc::ptr_eq(&first.rules, &next.rules));
        assert!(Arc::ptr_eq(&first.rules[0], &next.rules[0]));
        assert!(Arc::ptr_eq(&first.source, &next.source));

        first.set_scope_root(Some(12));
        Arc::make_mut(&mut Arc::make_mut(&mut first.rules)[0])
            .declarations
            .clear();
        assert!(!Arc::ptr_eq(&first.rules, &next.rules));
        let third = cache.parse(ORIGIN, &url, CSS.into());
        assert_eq!(third.scope_root(), None);
        assert!(
            third.rules[0].declarations[0]
                .value
                .contains("https://cdn.test/a/logo.png")
        );
        assert!(Arc::ptr_eq(&next.rules[0], &third.rules[0]));
    }

    #[test]
    fn link_cache_checks_profile_origin_response_url_and_complete_source() {
        let cache = LinkSheetCache::default();
        let url = url::Url::parse("https://cdn.test/a/main.css").unwrap();
        let first = cache.parse(ORIGIN, &url, CSS.into());
        let redirected = url.join("../b/main.css").unwrap();
        for other in [
            LinkSheetCache::default().parse(ORIGIN, &url, CSS.into()),
            cache.parse("https://sub.example.org", &url, CSS.into()),
            cache.parse(ORIGIN, &redirected, CSS.into()),
            cache.parse(ORIGIN, &url, CSS.replace("logo", "icon").into()),
        ] {
            assert!(!Arc::ptr_eq(&first.rules[0], &other.rules[0]));
        }
        let opaque = cache.parse("null", &url, CSS.into());
        let another = cache.parse("null", &url, CSS.into());
        assert!(!Arc::ptr_eq(&opaque.rules[0], &another.rules[0]));
        let changed = cache.parse(ORIGIN, &url, CSS.replace("logo", "icon").into());
        assert!(
            changed.rules[0].declarations[0]
                .value
                .contains("https://cdn.test/a/icon.png")
        );
    }

    #[test]
    fn link_cache_charges_expanded_selectors_and_copied_conditions() {
        let url = url::Url::parse("https://cdn.test/expanded.css").unwrap();
        let long = "a".repeat(8192);
        // 原文很小，但每条子规则各自保存展开的父选择器或外层条件。
        for (outer, inner, count) in [
            (format!(".{long}"), "&.x{color:red}", 128),
            (format!(".{long}"), "@media all{color:red}", 128),
            (format!("@media ({long})"), ".x{color:red}", 1024),
            (
                format!("@container {long} (width > 0px)"),
                ".x{color:red}",
                1024,
            ),
            (format!("@scope (.{long})"), ".x{color:red}", 2),
        ] {
            let cache = LinkSheetCache::default();
            let text: Arc<str> = format!("{outer}{{{}}}", inner.repeat(count)).into();
            assert!(text.len() < LinkSheetCache::MAX_SINGLE);
            let sheet = cache.parse(ORIGIN, &url, text);
            assert_eq!(sheet.rules.len(), count);
            assert!(cache.0.lock().unwrap().is_empty());
        }
        let cache = LinkSheetCache::default();
        let namespaced = "@namespace x 'urn:test'; [x|class] { color: red }";
        let sheet = cache.parse(ORIGIN, &url, namespaced.into());
        assert_eq!(sheet.rules.len(), 1);
        assert!(cache.0.lock().unwrap().is_empty());
    }

    #[test]
    fn link_cache_keeps_ordinary_media_and_nested_rules() {
        let cache = LinkSheetCache::default();
        let url = url::Url::parse("https://cdn.test/media.css").unwrap();
        let text = "@media (min-width: 30em) { .card { &.active { color: red } } }";
        let first = cache.parse(ORIGIN, &url, text.into());
        let second = cache.parse(ORIGIN, &url, text.into());
        assert_eq!(first.rules.len(), 1);
        assert_eq!(first.rules[0].media.len(), 1);
        assert!(Arc::ptr_eq(&first.rules[0], &second.rules[0]));
    }

    #[test]
    fn link_cache_evicts_least_recently_used_and_skips_oversize_sources() {
        let cache = LinkSheetCache::default();
        let url = |i| url::Url::parse(&format!("https://cdn.test/{i}.css")).unwrap();
        let first = cache.parse(ORIGIN, &url(0), CSS.into());
        let second = cache.parse(ORIGIN, &url(1), CSS.into());
        for i in 2..LinkSheetCache::MAX_ENTRIES {
            cache.parse(ORIGIN, &url(i), CSS.into());
        }
        cache.parse(ORIGIN, &url(0), CSS.into());
        cache.parse(ORIGIN, &url(LinkSheetCache::MAX_ENTRIES), CSS.into());
        let kept = cache.parse(ORIGIN, &url(0), CSS.into());
        let evicted = cache.parse(ORIGIN, &url(1), CSS.into());
        assert!(Arc::ptr_eq(&kept.rules[0], &first.rules[0]));
        assert!(!Arc::ptr_eq(&evicted.rules[0], &second.rules[0]));

        let large: Arc<str> = format!("{CSS}{}", " ".repeat(LinkSheetCache::MAX_SINGLE)).into();
        let a = cache.parse(ORIGIN, &url(0), large.clone());
        let b = cache.parse(ORIGIN, &url(0), large);
        assert!(!Arc::ptr_eq(&a.rules[0], &b.rules[0]));
    }
}
