//! The rules of every sheet, indexed so that an element is matched only against the rules that
//! could apply to it.

use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};

use super::animate::Keyframes;
use super::apply::says_revert;
use super::attr_fn::has_attr_call;
use super::bloom::{Bloom, bit_positions};
use super::calc::{has_sibling_count_fn, has_sibling_fn};
use super::cascade::Origin;
use super::font_units::{FontTable, SharedFontTable};
use super::layer::LayerOrder;
use super::media::{Environment, MediaQuery};
use super::profile;
use super::pseudo::PseudoElement;
use super::scope::{Reach, ScopeIndex};
use super::selector::{AttrSelector, Combinator, Compound, Pseudo, Selector, Visit, match_attr};
use super::sheet::{Declaration, RegisteredProperty, Rule, Sheet};

mod conditions;
mod invalidation;
pub(super) mod viewport;
use crate::dom::marks::Touch;
use crate::dom::{Dom, Node, NodeId, NodeKind};
use crate::fxhash::{FxHashMap, FxHashSet};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum RuleKey<'a> {
    Id(&'a str),
    Root,
    Class(&'a str),
    Tag(&'a str),
    Attr(&'a str),
    Any,
}

const META_HAS_REQ: u32 = 1 << 20;
const META_MULTI_REQ: u32 = 1 << 21;
const META_PSEUDO: u32 = 1 << 22;
const META_POINTER: u32 = 1 << 23;
const META_AUTHOR: u32 = 1 << 24;

/// A compact inline bucket entry (12 bytes): rule and selector indices plus the first required
/// ancestor Bloom bit positions and flags, so unmatched candidates can be rejected in L1 cache
/// without chasing into `Styler::rules`.
#[derive(Clone, Copy)]
pub(super) struct BucketEntry {
    pub(super) rule: u32,
    pub(super) selector: u32,
    meta: u32,
}

impl BucketEntry {
    fn new(
        rule: usize,
        selector: usize,
        required: &[u64],
        pseudo: bool,
        pointer: bool,
        author: bool,
    ) -> Self {
        let mut meta = 0u32;
        if let Some(&first) = required.first() {
            let [b0, b1] = bit_positions(first);
            meta |= u32::from(b0) | (u32::from(b1) << 10) | META_HAS_REQ;
            if required.len() > 1 {
                meta |= META_MULTI_REQ;
            }
        }
        if pseudo {
            meta |= META_PSEUDO;
        }
        if pointer {
            meta |= META_POINTER;
        }
        if author {
            meta |= META_AUTHOR;
        }
        Self {
            rule: rule as u32,
            selector: selector as u32,
            meta,
        }
    }

    #[inline]
    pub(super) fn bit0(self) -> u16 {
        (self.meta & 0x3ff) as u16
    }

    #[inline]
    pub(super) fn bit1(self) -> u16 {
        ((self.meta >> 10) & 0x3ff) as u16
    }

    #[inline]
    pub(super) fn has_req(self) -> bool {
        self.meta & META_HAS_REQ != 0
    }

    #[inline]
    pub(super) fn has_multi_req(self) -> bool {
        self.meta & META_MULTI_REQ != 0
    }

    #[inline]
    pub(super) fn is_pseudo(self) -> bool {
        self.meta & META_PSEUDO != 0
    }

    #[inline]
    pub(super) fn is_pointer(self) -> bool {
        self.meta & META_POINTER != 0
    }

    #[inline]
    pub(super) fn is_author(self) -> bool {
        self.meta & META_AUTHOR != 0
    }
}

/// 首个选择器内联，后续同名规则再扩展为有序列表。键只分配一次。
#[derive(Clone)]
enum Bucket {
    One(BucketEntry),
    Many(Vec<BucketEntry>),
}

impl std::ops::Deref for Bucket {
    type Target = [BucketEntry];

    fn deref(&self) -> &Self::Target {
        match self {
            Self::One(first) => std::slice::from_ref(first),
            Self::Many(entries) => entries,
        }
    }
}

type NamedBuckets = FxHashMap<Box<str>, Bucket>;

const _: () = assert!(size_of::<(Box<str>, Bucket)>() <= size_of::<(String, Vec<BucketEntry>)>());

/// The rules by what their subject must be, each list in the order the rules came; found by a
/// borrowed name, so that asking for an element's candidates allocates nothing.
#[derive(Clone, Default)]
struct Buckets {
    any: Vec<BucketEntry>,
    root: Vec<BucketEntry>,
    ids: NamedBuckets,
    classes: NamedBuckets,
    tags: NamedBuckets,
    attrs: NamedBuckets,
}

impl Buckets {
    fn push(&mut self, key: RuleKey<'_>, entry: BucketEntry) {
        let (map, name) = match key {
            RuleKey::Any => return self.any.push(entry),
            RuleKey::Root => return self.root.push(entry),
            RuleKey::Id(name) => (&mut self.ids, name),
            RuleKey::Class(name) => (&mut self.classes, name),
            RuleKey::Tag(name) => (&mut self.tags, name),
            RuleKey::Attr(name) => (&mut self.attrs, name),
        };
        if let Some(list) = map.get_mut(name) {
            match list {
                Bucket::One(first) => {
                    let mut entries = Vec::with_capacity(4);
                    entries.extend([*first, entry]);
                    *list = Bucket::Many(entries);
                }
                Bucket::Many(entries) => entries.push(entry),
            }
        } else {
            map.insert(name.into(), Bucket::One(entry));
        }
    }
}

/// 规则进入条件时只建一次索引。停用后保留条目和源顺序，不再参与匹配。
#[derive(Clone, Copy, PartialEq, Eq)]
enum RuleState {
    Deferred,
    Active,
    Inactive,
}

/// 规则声明不可变。索引一次，复用到每个命中元素，避免反复扫描长变量值。
#[derive(Clone, Copy, Default)]
pub(super) struct DeclarationFeatures {
    pub(super) sibling: bool,
    pub(super) attr: bool,
    pub(super) revert: bool,
}

/// 仅记录声明文本本身的依赖，不记录任何文档或媒体状态。未激活的规则无需扫描。
/// 规则能在不同文档间共享，标记本身就是完整结果，并发重复计算相同值也安全。
#[derive(Default, Debug)]
pub(super) struct DeclarationHints(AtomicU8);

impl Clone for DeclarationHints {
    fn clone(&self) -> Self {
        Self::default()
    }
}

impl DeclarationHints {
    const KNOWN: u8 = 1;
    const ATTR: u8 = 2;
    const REVERT: u8 = 4;
    const SIBLING: u8 = 8;
    const COUNT: u8 = 16;
    const STYLE: u8 = 32;

    fn read(&self, declarations: &[Declaration]) -> u8 {
        let mut flags = self.0.load(Ordering::Relaxed);
        if flags != 0 {
            return flags;
        }
        flags = Self::KNOWN;
        for decl in declarations {
            if flags & Self::ATTR == 0 && has_attr_call(&decl.value) {
                flags |= Self::ATTR;
            }
            if flags & Self::REVERT == 0 && says_revert(decl) {
                flags |= Self::REVERT;
            }
            if flags & Self::COUNT == 0 && has_sibling_fn(&decl.value) {
                flags |= Self::SIBLING;
                if has_sibling_count_fn(&decl.value) {
                    flags |= Self::COUNT;
                }
            }
            if decl.name == "content"
                && decl.value.contains("attr(")
                && decl.value.to_ascii_lowercase().contains("style")
            {
                flags |= Self::STYLE;
            }
        }
        self.0.store(flags, Ordering::Relaxed);
        flags
    }
}

/// A rule's origin, source order and tree. User agent rules apply in every tree.
#[derive(Clone)]
pub(super) struct RuleEntry {
    state: RuleState,
    pub(super) declarations: DeclarationFeatures,
    pub(super) origin: Origin,
    pub(super) order: usize,
    pub(super) tree: NodeId,
    /// Parent element of the owning `<style>` element for implicit `@scope` rules.
    pub(super) scope_root: Option<NodeId>,
    /// The place of the `@layer` the rule is in among those of all sheets; `LAYERLESS` when it
    /// is in none.
    pub(super) layer: u32,
    pub(super) rule: Arc<Rule>,
}

// 复用结构体已有的对齐空隙，不能增加每条规则的驻留开销。
#[cfg(target_pointer_width = "64")]
const _: () = assert!(size_of::<RuleEntry>() <= 40);

impl RuleEntry {
    pub(super) fn active(&self) -> bool {
        self.state == RuleState::Active
    }
}

/// The rules of every sheet, filed by what their subjects must be, so a node is matched only
/// against the rules that could apply to it, and by the tree the sheet is in — a shadow tree's
/// rules are its own, `:host` and `::slotted` the rules that reach out of one.
#[derive(Clone, Default)]
pub struct Styler {
    pub(super) rules: Vec<RuleEntry>,
    buckets: Buckets,
    /// Subset of `buckets` whose selector can differ between identical siblings under the same
    /// parent (`+`/`~`, `:nth-*`, `:has()`, `:dir()`, `:scope`, or `@scope`).
    sibling_buckets: Buckets,
    has_sibling_buckets: bool,
    /// Subset of `buckets` whose non-subject ancestor chain depends on sibling position or
    /// combinators (e.g. `.row:nth-child(even) .label` or `.a + .row .label`), disqualifying
    /// cross-parent cousin style sharing for matching descendants.
    cousin_buckets: Buckets,
    has_cousin_buckets: bool,
    scope: ScopeIndex,
    /// 跨树选择器不进入普通主体桶，变量依赖需单独收集。每条规则最多记录一次。
    cross_tree_rules: Vec<usize>,
    env: Environment,
    /// 每种媒体条件只测试一次，条件翻转后沿反向索引定位相关规则。
    media: conditions::Conditions,
    /// 仅复用上次翻转规则对应的主体，不保存计算样式或窗口几何。
    last_match: Option<invalidation::MediaMatch>,
    pub(super) viewport: viewport::Viewport,
    /// 克隆时先取文档覆盖状态，保证已记录覆盖的副本也取得对应的声明索引。
    variable_coverage: std::sync::OnceLock<invalidation::DocumentVersion>,
    /// 只记录规则本身的变量依赖。克隆共享声明，媒体开关和 DOM 候选仍分别判断。
    variables: std::sync::OnceLock<Arc<std::sync::Mutex<invalidation::VariableRules>>>,
    /// What the fonts of the elements measure.
    fonts: SharedFontTable,
    /// If every author rule belongs to a single tree, that tree's root: allows skipping per-rule
    /// tree checks in the common non-shadow-DOM case.
    single_tree: Option<NodeId>,
    /// Whether any rule has required ancestor Bloom tokens.
    uses_ancestors: bool,
    /// How many layers the sheets declare: the order between two layers is their numbering.
    pub(super) layers: u32,
    /// Whether any declaration says `revert` or `revert-layer`: the history it needs is kept only then.
    pub(super) revert: bool,
    /// The parts of elements the rules are about — `::before`, `::-webkit-scrollbar-thumb` —
    /// which are worked out beside each element. A page that says nothing about them pays
    /// nothing for them.
    pub(super) parts: Vec<PseudoElement>,
    /// What the selectors of the rules reach beyond the element they are about.
    features: Features,
    /// Every `@keyframes` the sheets declare, by name; a later one of the same name wins.
    keyframes: FxHashMap<String, Arc<Keyframes>>,
    /// Whether any of them has a length in a unit of the viewport.
    viewport_keyframes: bool,
    /// Every valid `@property` definition across active sheets, keyed by custom property name.
    pub(super) properties: FxHashMap<String, RegisteredProperty>,
    /// Whether any indexed rule is enclosed in a `@container` query.
    pub(super) has_container_queries: bool,
    /// style() 可以读取具名容器的自定义属性，或与其父元素的值比较。
    pub(super) has_style_queries: bool,
    /// Whether any indexed rule is enclosed in a `@starting-style` block.
    pub(super) has_starting_style: bool,
}

/// A sibling compound on the right side of `+` or `~`, optionally bounded by a `>` parent shape.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct SiblingTarget {
    shape: Compound,
    parent: Option<Compound>,
}

impl SiblingTarget {
    fn matches(&self, dom: &Dom, parent: NodeId, sibling: NodeId) -> bool {
        self.shape.is_on(dom, sibling)
            && self
                .parent
                .as_ref()
                .is_none_or(|want| want.is_on(dom, parent))
    }
}

#[derive(Clone, Debug)]
pub(super) struct AfterReader {
    pub(super) shape: Compound,
    pub(super) subject_only: bool,
}

/// What the selectors of the rules in use read beside the element itself, which decides what
/// else has to be worked out again when an element changes.
///
/// A changed element is worked out again with everything below it, so the combinators that read
/// ancestors need no flag. What a change reaches beside that is listed here.
#[derive(Clone, Debug, Default)]
pub struct Features {
    /// A selector reads the siblings of its subject, or how many there are (`+`, `~`, `:nth-*`,
    /// `:first-child`), or a declaration uses `sibling-index()` / `sibling-count()`: a change can
    /// reach the siblings of an element, and a child coming or going those of the other children.
    pub(super) sibling: bool,
    /// A declaration uses `sibling-count()`: adding or removing any child under a parent changes
    /// `sibling-count()` for all earlier siblings as well as later ones.
    pub(super) sibling_count: bool,
    /// :nth-*(... of S) 直接或经 :has() 内的祖先回读依赖兄弟属性。
    pub(super) sibling_nth_of: bool,
    /// Targets reachable only as the immediate next sibling of a changed element (`+` without a
    /// preceding `+`/`~`).
    sibling_next: Vec<SiblingTarget>,
    /// Targets reachable as any later sibling of a changed element (`~`, chained `+`, or nested).
    sibling_subsequent: Vec<SiblingTarget>,
    /// One of them counts what comes after the subject (`:nth-last-child(2n)`,
    /// `:last-of-type`): a change can reach any of the siblings before it, not only those after.
    pub(super) sibling_back: Vec<AfterReader>,
    /// One of them asks only whether anything comes after the subject (`:last-child`,
    /// `:only-child`): a change can reach the sibling just before it, and those after. What each
    /// says of its element.
    pub(super) sibling_edge: Vec<AfterReader>,
    /// A selector reads the `style` attribute (`[style]`) or `content: attr(style)`.
    pub(super) reads_style_attr: bool,
    /// 只有 :has() 参数内的 [style] 才让纯内联写入影响祖先或前置兄弟。
    has_reads_style_attr: bool,
    /// A selector has `:has()`: a change can reach any ancestor, as the subject of the rule.
    pub(super) has: bool,
    /// 在规则直接目标以外读取的类名和 data-/aria- 属性。
    /// 值为 true 表示至少一次出现在 :has() 内，需要向前和向上传播。
    attribute_reads: FxHashMap<Touch, bool>,
    reads_class_elsewhere: bool,
    /// 首次创建 class 时，只需检查可能影响其他元素的原始属性条件。
    indirect_class_attrs: Vec<AttrSelector>,
    has_reads_class_attr: bool,
    /// :has() 以 + 或 ~ 开头，或其嵌套选择器回读祖先在后续兄弟中的位置。
    pub(super) has_before: bool,
    /// 仅查找前置兄弟时使用。普通祖先仍按所有 :has() 主体判断。
    has_before_subjects: Vec<Compound>,
    /// A selector has `:empty`: a text changing from empty to not, or back, reaches its parent.
    pub(super) empty: bool,
    /// A selector has `:active`: the elements a button is held down inside are all reached.
    pub(crate) active: bool,
    /// A selector or scope boundary tests `:focus-within`.
    focus_within: bool,
    /// A selector or scope boundary observes custom element upgrades.
    pub(super) defined: bool,
    /// What `:has()`, `:empty` and `:active` stand next to somewhere other than the subject
    /// (`.callout:has(.x) > .title`): when an element like one of these is reached because its
    /// answer may have moved, what the selector goes on to may have changed too, so it is worked
    /// out again with everything below it and beside it. One the anchors do not describe is
    /// worked out alone.
    anchors: Vec<Compound>,
    /// The shapes of elements that any `:has()` selector can evaluate on: only ancestors (or
    /// earlier siblings for `:has(+ ...)`) matching one of these need re-evaluation.
    has_subjects: Vec<Compound>,
    /// 仅收集可能改变其他元素匹配结果的 :has()，避免与无关的 :hover 锚点交叉。
    has_anchors: Vec<(Compound, Option<Box<Selector>>)>,
    /// The shapes of elements that any `:empty` selector can evaluate on.
    empty_subjects: Vec<Compound>,
}

impl Features {
    fn note(&mut self, visit: Visit<'_>, in_has: bool) {
        match visit {
            Visit::Combinator(Combinator::Next | Combinator::Subsequent) if !in_has => {
                self.sibling = true;
            }
            Visit::Relative(Combinator::Next | Combinator::Subsequent) => self.has_before = true,
            Visit::Pseudo(Pseudo::Has(_)) => self.has = true,
            Visit::AncestorNth { filtered } => {
                self.sibling = true;
                self.sibling_nth_of |= filtered;
            }
            Visit::Pseudo(Pseudo::Nth { of, .. }) if !in_has => {
                self.sibling = true;
                if of.is_some() {
                    self.sibling_nth_of = true;
                }
            }
            Visit::Pseudo(Pseudo::Empty) => self.empty = true,
            Visit::Pseudo(Pseudo::Active) => self.active = true,
            Visit::Pseudo(Pseudo::FocusWithin) => self.focus_within = true,
            Visit::Pseudo(Pseudo::Defined) => self.defined = true,
            Visit::Attribute {
                attr,
                local,
                same_subject,
            } => {
                let name = attr.name.as_str();
                if name.eq_ignore_ascii_case("style") {
                    self.reads_style_attr = true;
                    self.has_reads_style_attr |= in_has;
                } else if !local && name.eq_ignore_ascii_case("class") {
                    self.reads_class_elsewhere = true;
                    self.has_reads_class_attr |= in_has;
                    if !same_subject && !self.indirect_class_attrs.contains(attr) {
                        self.indirect_class_attrs.push(attr.clone());
                    }
                } else if !local && let Some(touch) = Touch::data_or_aria(name) {
                    *self.attribute_reads.entry(touch).or_default() |= in_has;
                }
            }
            Visit::ClassDependency(class) => {
                let token = Touch::class_token(class);
                *self.attribute_reads.entry(token).or_default() |= in_has;
            }
            Visit::SiblingTarget {
                shape,
                parent,
                next_only,
            } if !in_has => {
                self.sibling = true;
                let target = SiblingTarget {
                    shape: shape.map_or_else(Compound::default, Compound::anchor),
                    parent: parent.map(Compound::anchor),
                };
                let list = if next_only {
                    &mut self.sibling_next
                } else {
                    &mut self.sibling_subsequent
                };
                if !list.contains(&target) {
                    list.push(target);
                }
            }
            Visit::Anchor(compound) => push_unique(&mut self.anchors, compound.anchor()),
            Visit::HasSubject {
                compound,
                propagates,
                reads_following_siblings,
                reads_ancestor_position,
            } => {
                let shape = compound.has_subject_shape();
                self.has_before |= reads_ancestor_position;
                if reads_following_siblings || reads_ancestor_position {
                    push_unique(&mut self.has_before_subjects, shape.clone());
                }
                if propagates {
                    let condition = compound.required_descendant();
                    // 同一锚点可能用于多条规则。条件不同就不能凭其中一条剪枝。
                    if let Some((_, common)) =
                        self.has_anchors.iter_mut().find(|(old, _)| old == &shape)
                    {
                        if common.as_deref() != condition {
                            *common = None;
                        }
                    } else {
                        self.has_anchors
                            .push((shape.clone(), condition.cloned().map(Box::new)));
                    }
                }
                push_unique(&mut self.has_subjects, shape);
            }
            Visit::EmptySubject(compound) => {
                push_unique(&mut self.empty_subjects, compound.anchor());
            }
            _ => {}
        }
    }

    pub(super) fn local_attribute_change(&self, dom: &Dom, id: NodeId, touch: Touch) -> bool {
        match touch {
            Touch::Style => !self.reads_style_attr,
            Touch::ClassAndStyle(key) => {
                !self.reads_style_attr
                    && !self.reads_class_elsewhere
                    && !self.attribute_reads.contains_key(&Touch::ClassToken(key))
            }
            Touch::ClassCreated(key) => {
                // 旧值缺失，只有新增属性能命中的条件才可能改变。复用完整属性匹配，
                // 保留大小写、命名空间与所有运算符的语义。
                !self.attribute_reads.contains_key(&Touch::ClassToken(key))
                    && dom.get(id).is_some_and(|node| {
                        !self
                            .indirect_class_attrs
                            .iter()
                            .any(|attr| match_attr(dom, id, node, attr))
                    })
            }
            Touch::ClassToken(_) if self.reads_class_elsewhere => false,
            Touch::ClassToken(_) | Touch::DataOrAria(_) => {
                !self.attribute_reads.contains_key(&touch)
            }
            _ => false,
        }
    }

    pub(super) fn may_affect_has(&self, touch: Touch) -> bool {
        let touch = match touch {
            Touch::ClassCreated(key) => Touch::ClassToken(key),
            other => other,
        };
        match touch {
            Touch::Style => self.has_reads_style_attr,
            Touch::ClassToken(_) if self.has_reads_class_attr => true,
            Touch::ClassToken(_) | Touch::DataOrAria(_) => {
                self.attribute_reads.get(&touch).copied().unwrap_or(false)
            }
            _ => true,
        }
    }

    /// Whether attribute/class mutations on an element can reach any sibling without a child-list
    /// mutation.
    pub(super) fn has_attr_sibling_reach(&self) -> bool {
        self.sibling_nth_of || !self.sibling_next.is_empty() || !self.sibling_subsequent.is_empty()
    }

    pub(super) fn has_subsequent_targets(&self) -> bool {
        !self.sibling_subsequent.is_empty()
    }

    pub(super) fn has_next_targets(&self) -> bool {
        !self.sibling_next.is_empty()
    }

    pub(super) fn is_subsequent_target(&self, dom: &Dom, parent: NodeId, sibling: NodeId) -> bool {
        self.sibling_subsequent
            .iter()
            .any(|target| target.matches(dom, parent, sibling))
    }

    pub(super) fn is_next_target(&self, dom: &Dom, parent: NodeId, sibling: NodeId) -> bool {
        self.sibling_next
            .iter()
            .any(|target| target.matches(dom, parent, sibling))
    }

    /// Whether the style of what is beside and below `id` may follow a change of the answer
    /// `id` gives to `:has()`, `:empty` or `:active`.
    pub(super) fn is_anchor(&self, dom: &Dom, id: NodeId) -> bool {
        self.anchors.iter().any(|anchor| anchor.is_on(dom, id))
    }

    /// Whether `id` could be evaluated against any `:has()` rule in the active stylesheets.
    pub(super) fn is_has_subject(&self, dom: &Dom, id: NodeId) -> bool {
        self.has_subjects.iter().any(|shape| shape.is_on(dom, id))
    }

    pub(super) fn is_has_anchor(&self, dom: &Dom, id: NodeId) -> bool {
        self.has_anchors
            .iter()
            .any(|(shape, _)| shape.is_on(dom, id))
    }

    /// 所有可能从该节点传播的 :has() 都必须依赖同一条件。每个根每轮最多
    /// 查一次后代，避免大量选择器各自扫描整棵树。
    pub(super) fn has_anchor_misses(&self, dom: &Dom, id: NodeId) -> bool {
        let mut required = None;
        for (shape, condition) in &self.has_anchors {
            if !shape.is_on(dom, id) {
                continue;
            }
            let Some(selector) = condition.as_deref() else {
                return false;
            };
            if required.is_some_and(|other| other != selector) {
                return false;
            }
            required = Some(selector);
        }
        required.is_some_and(|selector| {
            !selector.matches_relative(dom, id, &Default::default(), &mut Default::default())
        })
    }

    pub(super) fn is_has_before_subject(&self, dom: &Dom, id: NodeId) -> bool {
        if self.sibling_nth_of || self.has_before_subjects.is_empty() {
            return self.is_has_subject(dom, id);
        }
        self.has_before_subjects
            .iter()
            .any(|shape| shape.is_on(dom, id))
    }

    /// Whether `id` could be evaluated against any `:empty` rule in the active stylesheets.
    pub(super) fn is_empty_subject(&self, dom: &Dom, id: NodeId) -> bool {
        self.empty_subjects.iter().any(|shape| shape.is_on(dom, id))
    }
}

fn push_unique(list: &mut Vec<Compound>, shape: Compound) {
    if !list.contains(&shape) {
        list.push(shape);
    }
}

/// 只在选择器索引中跳过被后一个副本完全覆盖的外链规则。层的首次声明、
/// CSSOM 的各个节点和非选择器规则仍按完整的样式表序列处理。
fn redundant_links(sheets: &[(Origin, &Sheet, NodeId)], order: &LayerOrder) -> Vec<bool> {
    let links = sheets
        .iter()
        .enumerate()
        .rev()
        .filter(|(_, (origin, sheet, _))| {
            *origin == Origin::Author && sheet.base().is_some() && !sheet.rules.is_empty()
        });
    if links.clone().nth(1).is_none() {
        return Vec::new();
    }
    let mut later = FxHashMap::default();
    let mut skip = Vec::new();
    for (at, (_, sheet, tree)) in links {
        let key = (sheet.id(), *tree, sheet.scope_root());
        let Some(last) = later.insert(key, at) else {
            continue;
        };
        let other = sheets[last].1;
        // 同源文本不保证规则相同。仅接受解析后共享的规则，按实际层序比较，
        // 包括嵌套的匿名层（它们在不同位置具有不同序号）。
        if sheet.base() == other.base()
            && sheet.layers == other.layers
            && (0..sheet.layers.len() as u32).all(|i| order.place(at, i) == order.place(last, i))
            && (Arc::ptr_eq(&sheet.rules, &other.rules)
                || sheet.rules.len() == other.rules.len()
                    && sheet
                        .rules
                        .iter()
                        .zip(other.rules.iter())
                        .all(|(a, b)| Arc::ptr_eq(a, b)))
        {
            if skip.is_empty() {
                skip.resize(sheets.len(), false);
            }
            skip[at] = true;
        }
    }
    skip
}

/// 同一轮构建中，统计类名和建立索引需要相同的媒体查询结果。仅借用原始条件，
/// 不跨窗口、视口尺寸或偏好变化保存匹配结果。
struct ActiveMedia<'a> {
    env: &'a Environment,
    results: FxHashMap<&'a str, bool>,
}

impl<'a> ActiveMedia<'a> {
    fn new(env: &'a Environment) -> Self {
        Self {
            env,
            results: FxHashMap::default(),
        }
    }

    fn matches(&mut self, rule: &'a Rule) -> bool {
        rule.media.iter().all(|query| {
            *self
                .results
                .entry(query.text())
                .or_insert_with(|| query.matches(self.env))
        })
    }

    fn into_queries(self) -> Vec<(MediaQuery, bool)> {
        self.results
            .into_iter()
            .map(|(text, matched)| (MediaQuery::new(text), matched))
            .collect()
    }

    /// 统计主体类频时即记下规则开关，随后建桶不再重复散列媒体条件。
    fn initial_state(&mut self, rule: &'a Rule, freq: &mut FxHashMap<&'a str, usize>) -> RuleState {
        if !self.matches(rule) {
            return RuleState::Deferred;
        }
        for selector in &rule.selectors.0 {
            for class in selector.subject().classes() {
                *freq.entry(class.as_str()).or_default() += 1;
            }
        }
        RuleState::Active
    }
}

impl Features {
    fn note_after_readers(&mut self, selector: &Selector, scoped: bool) {
        let readers = selector.after_readers();
        if readers.is_empty() {
            return;
        }
        let subject_only = !scoped && selector.positions_on_subject();
        for (shape, edge) in readers {
            let bucket = if edge {
                &mut self.sibling_edge
            } else {
                &mut self.sibling_back
            };
            bucket.push(AfterReader {
                shape,
                subject_only,
            });
        }
    }

    fn note_rule(&mut self, rule: &Rule) -> DeclarationFeatures {
        for scope in &rule.scopes {
            for list in scope.root.iter().chain(scope.limit.iter()) {
                for selector in &list.0 {
                    self.note_after_readers(selector, true);
                    selector.visit(false, false, &mut |visit, in_has| {
                        self.note(visit, in_has);
                    });
                }
            }
        }
        for (selector, hint) in rule.selectors.0.iter().zip(rule.hints()) {
            if hint.local_key_only {
                continue;
            }
            self.note_after_readers(selector, !rule.scopes.is_empty());
            selector.visit(true, false, &mut |visit, in_has| {
                self.note(visit, in_has);
            });
        }
        let flags = rule.declaration_hints.read(&rule.declarations);
        self.sibling |= flags & DeclarationHints::SIBLING != 0;
        self.sibling_count |= flags & DeclarationHints::COUNT != 0;
        self.reads_style_attr |= flags & DeclarationHints::STYLE != 0;
        DeclarationFeatures {
            attr: flags & DeclarationHints::ATTR != 0,
            sibling: flags & DeclarationHints::SIBLING != 0,
            revert: flags & DeclarationHints::REVERT != 0,
        }
    }
}

impl Styler {
    /// The cascade of `sheets`, in order, each with where it comes from and the tree it is in,
    /// for `env`.
    pub fn new(sheets: &[(Origin, &Sheet, NodeId)], env: &Environment) -> Self {
        let mut out = Styler {
            env: env.clone(),
            fonts: SharedFontTable::default(),
            ..Styler::default()
        };
        let order = LayerOrder::new(
            &sheets
                .iter()
                .map(|(_, sheet, tree)| (*tree, *sheet))
                .collect::<Vec<_>>(),
        );
        out.layers = order.count();
        for (_, sheet, _) in sheets {
            out.keyframes
                .extend(sheet.keyframes.iter().map(|(n, k)| (n.clone(), k.clone())));
            out.viewport_keyframes |= sheet.keyframes.iter().any(|(_, k)| k.uses_viewport());
            for prop in &sheet.properties {
                out.properties.insert(prop.name.clone(), prop.clone());
            }
        }
        let skip = redundant_links(sheets, &order);
        let indexed = sheets
            .iter()
            .enumerate()
            .filter(|(i, _)| skip.is_empty() || !skip[*i]);
        out.rules
            .reserve_exact(indexed.clone().map(|(_, (_, sheet, _))| sheet.len()).sum());
        let mut media = ActiveMedia::new(env);
        let mut class_freq = FxHashMap::default();
        let mut author_tree: Option<Option<NodeId>> = None;
        for (ordinal, (origin, sheet, tree)) in indexed {
            for rule in sheet.rules.iter() {
                if *origin == Origin::Author {
                    author_tree = Some(match author_tree {
                        None => Some(*tree),
                        Some(Some(prev)) if prev == *tree => Some(prev),
                        _ => None,
                    });
                }
                // 顺序在解析样式表时已经确定，不能取决于哪个断点先被访问。
                let index = out.rules.len();
                if !rule.media.is_empty() {
                    out.media.push(index);
                }
                out.rules.push(RuleEntry {
                    state: media.initial_state(rule, &mut class_freq),
                    declarations: DeclarationFeatures::default(),
                    origin: *origin,
                    order: index + 1,
                    tree: *tree,
                    scope_root: sheet.scope_root(),
                    layer: order.place(ordinal, rule.layer),
                    rule: Arc::clone(rule),
                });
            }
        }
        for index in 0..out.rules.len() {
            if out.rules[index].active() {
                out.index_rule(index, &class_freq);
            }
        }
        out.single_tree = author_tree.flatten();
        out.media.queries = media.into_queries();
        out
    }

    fn index_rule(&mut self, index: usize, class_freq: &FxHashMap<&str, usize>) {
        let entry = &mut self.rules[index];
        debug_assert!(entry.active());
        let (origin, tree, rule) = (entry.origin, entry.tree, &entry.rule);
        // 选择器依赖只增不减，用于保守地缩小失效范围。实际匹配单独判断规则开关。
        entry.declarations = self.features.note_rule(rule);
        self.revert |= entry.declarations.revert;
        self.has_container_queries |= !rule.containers.is_empty();
        if !self.has_style_queries {
            self.has_style_queries = rule.containers.iter().any(|q| q.has_style_query());
        }
        self.has_starting_style |= rule.starting;
        let author = origin == Origin::Author;
        let has_scopes = !rule.scopes.is_empty();
        let uses_sibling_fn = entry.declarations.sibling;
        for (k, selector) in rule.selectors.0.iter().enumerate() {
            let hint = &rule.hints()[k];
            let required = &hint.required;
            if !required.is_empty() {
                self.uses_ancestors = true;
            }
            if let Some(part) = selector.pseudo_element()
                && !self.parts.contains(&part)
            {
                self.parts.push(part);
            }
            let subject = selector.subject();
            let reach = subject.reach;
            let entry = BucketEntry::new(
                index,
                k,
                required,
                selector.pseudo_element().is_some(),
                hint.pointer,
                author,
            );
            if reach == Reach::Own {
                if subject.foreign {
                    continue;
                }
                let key = selector.key_with(class_freq);
                if (has_scopes
                    || uses_sibling_fn
                    || (!hint.local_key_only && selector.is_sibling_sensitive()))
                    && !matches!(key, RuleKey::Root)
                {
                    self.sibling_buckets.push(key, entry);
                    self.has_sibling_buckets = true;
                }
                if !hint.local_key_only
                    && selector.is_cousin_sensitive()
                    && !matches!(key, RuleKey::Root)
                {
                    self.cousin_buckets.push(key, entry);
                    self.has_cousin_buckets = true;
                }
                self.buckets.push(key, entry);
            } else {
                if self.cross_tree_rules.last() != Some(&index) {
                    self.cross_tree_rules.push(index);
                }
                self.scope.add(tree, entry, reach);
            }
        }
    }

    /// How the rules are filed and what they read, as lines of text: for the benchmark.
    #[doc(hidden)]
    pub fn report(&self) -> String {
        let count = |lists: &NamedBuckets| lists.values().map(|bucket| bucket.len()).sum::<usize>();
        let any = &self.buckets.any;
        let selector = |entry: &BucketEntry| {
            &self.rules[entry.rule as usize].rule.selectors.0[entry.selector as usize]
        };
        let with_ancestors = any.iter().filter(|at| at.has_req()).count();
        let parts = any.iter().filter(|at| at.is_pseudo()).count();
        let single = any
            .iter()
            .filter(|at| selector(at).part_count() == 1)
            .count();
        format!(
            "rules {}; buckets: any {} ({} need an ancestor, {} about a pseudo-element, {} one compound), root {}, id {}, class {}, tag {}, attr {}
  after-readers: count {:?}
  edge {:?}",
            self.rules.iter().filter(|rule| rule.active()).count(),
            any.len(),
            with_ancestors,
            parts,
            single,
            self.buckets.root.len(),
            count(&self.buckets.ids),
            count(&self.buckets.classes),
            count(&self.buckets.tags),
            count(&self.buckets.attrs),
            self.features.sibling_back,
            self.features.sibling_edge,
        )
    }

    /// What the selectors reach beside the element they are about.
    pub(crate) fn features(&self) -> &Features {
        &self.features
    }

    /// Whether any rule has a `:focus-within` selector.
    pub(crate) fn focus_within(&self) -> bool {
        self.features.focus_within
    }

    /// The `@keyframes` a name stands for.
    pub(super) fn keyframes(&self, name: &str) -> Option<Arc<Keyframes>> {
        self.keyframes.get(name).cloned()
    }

    pub fn environment(&self) -> &Environment {
        &self.env
    }

    pub(super) fn fonts(&self) -> &FontTable {
        &self.fonts
    }

    pub(super) fn shared_fonts(&self) -> SharedFontTable {
        SharedFontTable::clone(&self.fonts)
    }

    /// Whether what an `@keyframes` rule comes to depends on the size of the window.
    pub(crate) fn viewport_keyframes(&self) -> bool {
        self.viewport_keyframes
    }

    /// Measures the fonts of the elements with `fonts` from here on.
    pub(crate) fn set_fonts(&mut self, fonts: SharedFontTable) {
        self.fonts = fonts;
    }

    /// 原地切换媒体规则。无变化返回空目标，无法圈定影响范围时要求全量级联。
    pub(crate) fn set_environment(
        &mut self,
        env: &Environment,
        dom: &Dom,
    ) -> Option<FxHashSet<NodeId>> {
        if self.env.width != env.width || self.env.height != env.height {
            self.viewport.resize(dom);
        }
        self.env.clone_from(env);
        let changes = self.media.changes(env, &self.rules);
        if changes.is_empty() {
            return Some(FxHashSet::default());
        }
        // DOM 还有变更时仅匹配新树无法证明旧选择器的影响范围。
        let targets = if dom.has_changes()
            || changes
                .iter()
                .any(|&(i, _)| self.rules[i].origin != Origin::Author)
        {
            None
        } else {
            self.media_targets(dom, &changes)
        };
        // 只有首次建桶的规则会扩大候选范围。完整缓存行也记录已经入桶的停用规则，
        // 其再次启用只需由回放路径检查当前开关。
        let new_buckets = changes
            .iter()
            .any(|&(i, enabled)| enabled && self.rules[i].state == RuleState::Deferred);
        if new_buckets {
            self.viewport.buckets_changed(dom, targets.as_ref());
        }
        if new_buckets
            || self
                .variable_coverage
                .get()
                .is_some_and(|v| !v.matches(dom))
        {
            self.variable_coverage.take();
        }
        // 新激活规则只需任一必要的主体类名，省去重复统计整页类频。
        let first_class = FxHashMap::default();
        for (index, enabled) in changes {
            if enabled {
                if std::mem::replace(&mut self.rules[index].state, RuleState::Active)
                    == RuleState::Deferred
                {
                    self.index_rule(index, &first_class);
                }
            } else {
                self.rules[index].state = RuleState::Inactive;
            }
        }
        targets
    }

    #[inline]
    pub(super) fn uses_ancestors(&self) -> bool {
        self.uses_ancestors
    }

    #[inline]
    pub(super) fn is_single_tree(&self, tree: NodeId) -> bool {
        self.single_tree == Some(tree)
    }

    #[inline]
    fn entry_passes_bloom(&self, cand: BucketEntry, bloom: Option<&Bloom>) -> bool {
        let Some(bloom) = bloom else {
            return true;
        };
        if cand.has_req() && !bloom.may_have_bits(cand.bit0(), cand.bit1()) {
            return false;
        }
        if cand.has_multi_req() {
            let entry = &self.rules[cand.rule as usize];
            if !entry.rule.hints()[cand.selector as usize].required[1..]
                .iter()
                .all(|token| bloom.may_have(*token))
            {
                return false;
            }
        }
        true
    }

    #[inline]
    pub(super) fn has_sibling_or_cousin_buckets(&self) -> bool {
        self.has_sibling_buckets || self.has_cousin_buckets
    }

    /// Whether any universal (`any`) sibling-sensitive rule passes the ancestor Bloom filter of
    /// the current parent. Computed once per parent and reused across all its children.
    pub(super) fn any_sibling_sensitive_active(&self, bloom: Option<&Bloom>) -> bool {
        self.has_sibling_buckets
            && self
                .sibling_buckets
                .any
                .iter()
                .any(|&cand| self.entry_passes_bloom(cand, bloom))
    }

    /// Whether any universal (`any`) cousin-sensitive rule passes the ancestor Bloom filter.
    pub(super) fn any_cousin_sensitive_active(&self, bloom: Option<&Bloom>) -> bool {
        self.has_cousin_buckets
            && self
                .cousin_buckets
                .any
                .iter()
                .any(|&cand| self.entry_passes_bloom(cand, bloom))
    }

    /// Whether any sibling-sensitive rule could candidate-match `node` under the current parent's
    /// ancestor Bloom filter. Returning `false` proves two identical siblings under this parent
    /// match the exact same rule set.
    pub(super) fn may_match_sibling_sensitive(
        &self,
        node: &Node,
        bloom: Option<&Bloom>,
        any_active: bool,
    ) -> bool {
        self.has_sibling_buckets
            && self.may_match_bucket_set(&self.sibling_buckets, node, bloom, any_active)
    }

    /// Whether any cousin-sensitive rule (an ancestor selector reading sibling state) could
    /// candidate-match `node` under the current ancestor Bloom filter.
    pub(super) fn may_match_cousin_sensitive(
        &self,
        node: &Node,
        bloom: Option<&Bloom>,
        any_active: bool,
    ) -> bool {
        self.has_cousin_buckets
            && self.may_match_bucket_set(&self.cousin_buckets, node, bloom, any_active)
    }

    fn may_match_bucket_set(
        &self,
        buckets: &Buckets,
        node: &Node,
        bloom: Option<&Bloom>,
        any_active: bool,
    ) -> bool {
        if any_active {
            return true;
        }
        let check = |list: &[BucketEntry]| {
            list.iter()
                .any(|&cand| self.entry_passes_bloom(cand, bloom))
        };
        if !buckets.tags.is_empty()
            && let Some(list) = node.tag().and_then(|tag| buckets.tags.get(tag))
            && check(list)
        {
            return true;
        }
        if !buckets.ids.is_empty()
            && let Some(list) = node.attr("id").and_then(|id| buckets.ids.get(id))
            && check(list)
        {
            return true;
        }
        if !buckets.classes.is_empty() {
            for class in node.classes() {
                if let Some(list) = buckets.classes.get(class.as_ref())
                    && check(list)
                {
                    return true;
                }
            }
        }
        if !buckets.attrs.is_empty() {
            for (name, _) in node.attrs() {
                if let Some(list) = buckets.attrs.get(name.as_ref())
                    && check(list)
                {
                    return true;
                }
            }
        }
        false
    }

    /// Visits every candidate selector that could apply to `id` without allocating.
    /// `from_scope` is true for cross-tree candidates (`:host`, `::slotted`, `::part`).
    pub(super) fn for_each_candidate(
        &self,
        dom: &Dom,
        id: NodeId,
        mut visit: impl FnMut(BucketEntry, bool),
    ) {
        let Some(node) = dom.get(id) else {
            return;
        };
        let mut count = 0usize;
        let counting = profile::is_enabled();
        let mut emit = |list: &[BucketEntry], from_scope: bool| {
            if counting {
                count += list.len();
            }
            for &entry in list {
                visit(entry, from_scope);
            }
        };
        self.buckets.for_each(dom, node, |list| emit(list, false));
        if self.scope.has_any() {
            self.scope.for_each_extra(dom, id, |list| emit(list, true));
        }
        if counting {
            profile::count(profile::Counter::Candidates, count);
        }
    }
}

impl Buckets {
    #[inline]
    fn for_each(&self, dom: &Dom, node: &Node, mut emit: impl FnMut(&[BucketEntry])) {
        emit(&self.any);
        if !self.root.is_empty() && is_document_root(dom, node) {
            emit(&self.root);
        }
        if let Some(list) = node.tag().and_then(|tag| self.tags.get(tag)) {
            emit(list);
        }
        if let Some(list) = node.attr("id").and_then(|id| self.ids.get(id)) {
            emit(list);
        }
        let classes = node.classes();
        if !classes.is_empty() {
            self.for_each_class_candidate(classes, &mut emit);
        }
        if !self.attrs.is_empty() {
            for (name, _) in node.attrs() {
                if let Some(list) = self.attrs.get(name.as_ref()) {
                    emit(list);
                }
            }
        }
    }

    fn for_each_class_candidate(&self, classes: &[Arc<str>], mut emit: impl FnMut(&[BucketEntry])) {
        if classes.len() == 1 {
            if let Some(list) = self.classes.get(classes[0].as_ref()) {
                emit(list);
            }
            return;
        }
        if classes.len() <= 8 {
            for (i, class) in classes.iter().enumerate() {
                if let Some(list) = self.classes.get(class.as_ref())
                    && !classes[..i].iter().any(|prev| prev == class)
                {
                    emit(list);
                }
            }
            return;
        }
        let mut seen_ptrs = [0usize; 16];
        let mut seen_len = 0usize;
        let mut overflow: Option<FxHashSet<usize>> = None;
        for class in classes {
            let Some(list) = self.classes.get(class.as_ref()) else {
                continue;
            };
            if list.is_empty() {
                continue;
            }
            let ptr = list.as_ptr() as usize;
            if let Some(set) = &mut overflow {
                if !set.insert(ptr) {
                    continue;
                }
            } else if seen_ptrs[..seen_len].contains(&ptr) {
                continue;
            } else if seen_len < seen_ptrs.len() {
                seen_ptrs[seen_len] = ptr;
                seen_len += 1;
            } else {
                let mut set: FxHashSet<usize> = seen_ptrs.into_iter().collect();
                if !set.insert(ptr) {
                    continue;
                }
                overflow = Some(set);
            }
            emit(list);
        }
    }
}

fn is_document_root(dom: &Dom, node: &Node) -> bool {
    node.parent()
        .is_some_and(|p| matches!(dom.get(p).map(|n| &n.kind), Some(NodeKind::Document)))
}

#[cfg(test)]
mod duplicate_links;

#[cfg(test)]
mod declaration_tests {
    use super::*;
    use crate::css::scope::{Matched, matched_rules_into};
    use crate::css::selector::MatchCache;

    #[test]
    fn rebuilding_reuses_only_declaration_bits_and_rechecks_media_conditions() {
        let dom = Dom::new();
        let sheet = Sheet::parse(
            ".base { color: red } @media (min-width: 800px) {
                .tile { --x: sibling-count(); color: revert-layer; content: attr(style) }
            }",
        );
        let build = |width| {
            Styler::new(
                &[(Origin::Author, &sheet, dom.document)],
                &Environment {
                    width,
                    ..Environment::default()
                },
            )
        };
        let hint = |i: usize| sheet.rules[i].declaration_hints.0.load(Ordering::Relaxed);
        let narrow = build(500.);
        assert_eq!(hint(0), DeclarationHints::KNOWN);
        assert_eq!(hint(1), 0);
        assert!(!narrow.buckets.classes.contains_key("tile"));
        drop(narrow);
        for _ in 0..2 {
            let wide = build(900.);
            assert!(wide.features.sibling_count && wide.features.reads_style_attr);
            assert!(wide.rules[1].declarations.attr && wide.rules[1].declarations.revert);
            assert_eq!(wide.sibling_buckets.classes["tile"].len(), 1);
            assert_ne!(hint(1), 0);
        }
        let narrow = build(500.);
        assert!(!narrow.rules[1].active());
        assert!(!narrow.features.sibling_count && !narrow.features.reads_style_attr);
        assert!(!narrow.revert);
    }

    #[test]
    fn rewriting_urls_invalidates_previously_scanned_declarations() {
        let dom = Dom::new();
        let sheet = Sheet::parse("body { background-image: url(logo.png) }");
        let first = Styler::new(
            &[(Origin::Author, &sheet, dom.document)],
            &Environment::default(),
        );
        assert!(!first.rules[0].declarations.attr);
        drop(first);
        let sheet =
            sheet.with_base(url::Url::parse("https://example.com/assets/main.css").unwrap());
        assert_eq!(
            sheet.rules[0].declaration_hints.0.load(Ordering::Relaxed),
            0
        );
        let second = Styler::new(
            &[(Origin::Author, &sheet, dom.document)],
            &Environment::default(),
        );
        assert_eq!(
            second.rules[0].declarations.attr,
            sheet.rules[0]
                .declarations
                .iter()
                .any(|d| has_attr_call(&d.value))
        );
        assert_ne!(
            sheet.rules[0].declaration_hints.0.load(Ordering::Relaxed),
            0
        );
    }

    #[test]
    fn singleton_and_promoted_buckets_preserve_order_and_ignore_duplicate_classes() {
        let dom = Dom::new();
        let sheet = Sheet::parse(
            ".one, .shared { color: red } .shared { width: 1px }
             .shared + .dest { color: blue } .shared { width: 2px }",
        );
        let styler = Styler::new(
            &[(Origin::Author, &sheet, dom.document)],
            &Environment::default(),
        );
        assert!(matches!(styler.buckets.classes["one"], Bucket::One(_)));
        assert!(matches!(styler.buckets.classes["shared"], Bucket::Many(_)));
        assert!(styler.features.sibling);
        assert!(styler.sibling_buckets.classes.contains_key("dest"));
        let names: Vec<Arc<str>> = ["one", "shared", "one", "shared", "a", "b", "c", "d", "one"]
            .into_iter()
            .map(Arc::from)
            .collect();
        let mut entries = Vec::new();
        styler.buckets.for_each_class_candidate(&names, |list| {
            entries.extend(list.iter().map(|e| (e.rule, e.selector)));
        });
        assert_eq!(entries, [(0, 0), (0, 1), (1, 0), (3, 0)]);
    }

    #[test]
    fn matched_features_equal_rescanning_without_leaking_between_elements() {
        let dom = Dom::new();
        let sheet = Sheet::parse(
            "body { --a: attr(title) } body { --b: calc(sibling-count() + 1); color: revert-layer }
             head::before { content: attr(title); width: revert; --c: sibling-index() }
             head { color: red } html { --d: sibling-index() }",
        );
        let styler = Styler::new(
            &[(Origin::Author, &sheet, dom.document)],
            &Environment::default(),
        );
        let mut matched = Matched::default();
        let mut cache = MatchCache::default();
        let mut pool = Vec::new();
        for (id, expected) in [
            (dom.body, [true, true, true]),
            (dom.head, [false, false, false]),
            (dom.html, [false, true, false]),
            (dom.body, [true, true, true]),
        ] {
            matched_rules_into(
                &dom,
                &styler,
                id,
                true,
                false,
                &mut cache,
                &FxHashMap::default(),
                None,
                &mut matched,
                &mut pool,
            );
            let flags = matched.element_features;
            assert_eq!([flags.attr, flags.sibling, flags.revert], expected);
            assert_eq!(
                flags.attr,
                matched.element.iter().any(|(_, d)| has_attr_call(&d.value))
            );
            assert_eq!(
                flags.sibling,
                matched
                    .element
                    .iter()
                    .any(|(_, d)| has_sibling_fn(&d.value))
            );
            assert_eq!(
                flags.revert,
                matched.element.iter().any(|(_, d)| says_revert(d))
            );
            if id == dom.head {
                assert!(!matched.parts.is_empty());
            }
        }
    }

    #[test]
    fn function_checks_match_ascii_window_search_including_unicode_prefixes() {
        for text in [
            "",
            "a(",
            "calc(颜色 + AtTr(title))",
            "SIBLING-INDEX(",
            "éSiBlInG-CoUnT()",
            "attr (title)",
            "sibling-foo()",
            "函数(foo) var(名) calc(sibling-index())",
            "xattr(",
            "📝(📝(📝(📝(",
            "sibling-index(1) attr(x)",
        ] {
            let contains = |needle: &[u8]| {
                text.as_bytes()
                    .windows(needle.len())
                    .any(|w| w.eq_ignore_ascii_case(needle))
            };
            assert_eq!(has_attr_call(text), contains(b"attr("));
            assert_eq!(
                has_sibling_fn(text),
                contains(b"sibling-index(") || contains(b"sibling-count(")
            );
        }
    }
}
