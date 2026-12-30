//! 媒体条件翻转时只检查发生变化的规则。这里的选择器只读取 DOM，
//! 不依赖将要更新的计算值。容器条件暂不筛掉，交给正式级联判断。

use super::{BucketEntry, Buckets, Dom, FxHashMap, FxHashSet, NodeId, Reach, Styler};
use crate::css::bloom::Ancestors;
use crate::css::selector::{MatchContext, MatchMemo};
use crate::css::sheet::Declaration;
use std::sync::Arc;

#[derive(Clone)]
pub(super) struct DocumentVersion {
    identity: Arc<()>,
    revision: u64,
    document: NodeId,
    html: NodeId,
}

impl From<&Dom> for DocumentVersion {
    fn from(dom: &Dom) -> Self {
        Self {
            identity: Arc::clone(dom.style_identity()),
            revision: dom.revision,
            document: dom.document,
            html: dom.html,
        }
    }
}

impl DocumentVersion {
    pub(super) fn matches(&self, dom: &Dom) -> bool {
        self.revision == dom.revision
            && self.document == dom.document
            && self.html == dom.html
            && Arc::ptr_eq(&self.identity, dom.style_identity())
    }
}

/// 复用范围限定在同一份 Styler。选择器除 DOM 版本外还可能读取
/// 直接写入的编辑、焦点状态。使用完整索引序列，避免哈希碰撞和尺寸近似。
#[derive(Clone)]
pub(super) struct MatchState {
    version: DocumentVersion,
    focused: Option<NodeId>,
    active: Option<NodeId>,
    focus_visible: bool,
    design_mode: bool,
}

impl From<&Dom> for MatchState {
    fn from(dom: &Dom) -> Self {
        Self {
            version: DocumentVersion::from(dom),
            focused: dom.focused,
            active: dom.active,
            focus_visible: dom.focus_visible,
            design_mode: dom.design_mode,
        }
    }
}

impl MatchState {
    pub(super) fn matches(&self, dom: &Dom) -> bool {
        self.version.matches(dom)
            && self.focused == dom.focused
            && self.active == dom.active
            && self.focus_visible == dom.focus_visible
            && self.design_mode == dom.design_mode
    }
}

#[derive(Clone)]
pub(super) struct MediaMatch {
    state: MatchState,
    rules: Vec<usize>,
    nodes: FxHashSet<NodeId>,
    local: FxHashSet<usize>,
}

impl Styler {
    pub(super) fn media_targets(
        &mut self,
        dom: &Dom,
        changes: &[(usize, bool)],
    ) -> Option<FxHashSet<NodeId>> {
        let rules = changes.iter().map(|&(i, _)| i);
        if let Some(last) = &self.last_match
            && last.state.matches(dom)
            && last.rules.iter().copied().eq(rules.clone())
        {
            return Some(last.nodes.clone());
        }
        let mut local = FxHashSet::default();
        let nodes = self.affected_nodes(
            dom,
            || dom.subtree(dom.document),
            rules.clone(),
            Some(&mut local),
        )?;
        self.last_match = Some(MediaMatch {
            state: MatchState::from(dom),
            rules: rules.collect(),
            nodes: nodes.clone(),
            local,
        });
        Some(nodes)
    }

    /// 先按主体特征索引，再检查组合器。媒体规则停用时也用同一套逻辑查找旧目标。
    fn affected_nodes(
        &self,
        dom: &Dom,
        subtree: impl FnOnce() -> Vec<NodeId>,
        rules: impl IntoIterator<Item = usize>,
        mut local_matches: Option<&mut FxHashSet<usize>>,
    ) -> Option<FxHashSet<NodeId>> {
        let mut rules = rules.into_iter().peekable();
        if rules.peek().is_none() {
            return Some(FxHashSet::default());
        }
        let mut buckets = Buckets::default();
        let freq = FxHashMap::default();
        let mut needs_ancestors = false;
        for index in rules {
            let entry = &self.rules[index];
            let rule = &entry.rule;
            if entry.tree != dom.document || !rule.scopes.is_empty() || rule.starting {
                return None;
            }
            for (k, selector) in rule.selectors.0.iter().enumerate() {
                if selector.subject().reach != Reach::Own {
                    return None;
                }
                if selector.subject().foreign {
                    continue;
                }
                let hint = &rule.hints()[k];
                let needs = &hint.required;
                needs_ancestors |= !needs.is_empty();
                buckets.push(
                    selector.key_with(&freq),
                    BucketEntry::new(index, k, needs, false, hint.pointer, false),
                );
            }
        }
        let mut nodes = FxHashSet::default();
        let mut memo = MatchMemo::default();
        let mut ancestors = Ancestors::default();
        for id in subtree() {
            let Some(node) = dom.get(id).filter(|n| n.is_element()) else {
                continue;
            };
            let bloom = needs_ancestors.then(|| ancestors.of(dom, id));
            let mut hit = false;
            let record = id != dom.html && local_matches.is_some();
            buckets.for_each(dom, node, |candidates| {
                for &candidate in candidates {
                    if hit && !record {
                        break;
                    }
                    if !self.entry_passes_bloom(candidate, bloom) {
                        continue;
                    }
                    let index = candidate.rule as usize;
                    let selector = &self.rules[index].rule.selectors.0[candidate.selector as usize];
                    if selector.matches_cached(dom, id, &MatchContext::default(), &mut memo)
                        || (candidate.is_pointer()
                            && selector.matches_with(
                                dom,
                                id,
                                &MatchContext {
                                    scope: None,
                                    hover_probe: Some(id),
                                },
                            ))
                    {
                        hit = true;
                        if record && let Some(matches) = &mut local_matches {
                            matches.insert(index);
                        }
                    }
                }
            });
            if hit {
                nodes.insert(id);
            }
        }
        Some(nodes)
    }
}

/// 按需收集声明中的变量依赖，不能只记读者：同值覆盖也会遮蔽新的父值。
#[derive(Default)]
pub(super) struct VariableRules {
    indexed: Vec<bool>,
    complete: bool,
    #[cfg(test)]
    scans: usize,
    readers: FxHashMap<String, Vec<usize>>,
    dynamic: Vec<usize>,
}

impl VariableRules {
    /// 文档可能只用到大型样式表中很少的类。每次从当前子树的主体桶补齐候选，
    /// 不缓存 DOM 命中结果，因此新增节点、改类名和启用新的媒体规则都能被发现。
    fn extend(&mut self, styler: &Styler, dom: &Dom, subtree: &[NodeId]) {
        if self.complete {
            return;
        }
        #[cfg(test)]
        {
            self.scans += 1;
        }
        self.indexed.resize(styler.rules.len(), false);
        if !styler.is_single_tree(dom.document) {
            // 多树样式表仍需考虑普通子树遍历不可见的目标。
            for index in 0..styler.rules.len() {
                self.index(styler, index);
            }
            self.complete = true;
            return;
        }
        // :host 等选择器不在主体桶里。单独收集依赖，有关变量变化时
        // affected_nodes 仍会回退，无关的跨树规则无需触发全表扫描。
        for &index in &styler.cross_tree_rules {
            self.index(styler, index);
        }
        // 一批相同类名的节点共享同一桶。地址只在不可变借用期间用于去重。
        let mut seen = FxHashSet::default();
        for &id in subtree {
            let Some(node) = dom.get(id).filter(|n| n.is_element()) else {
                continue;
            };
            styler.buckets.for_each(dom, node, |list| {
                if list.is_empty() || !seen.insert(list.as_ptr()) {
                    return;
                }
                for candidate in list {
                    self.index(styler, candidate.rule as usize);
                }
            });
        }
    }

    fn index(&mut self, styler: &Styler, index: usize) {
        if std::mem::replace(&mut self.indexed[index], true) {
            return;
        }
        for declaration in &styler.rules[index].rule.declarations {
            if !self.note(index, declaration) {
                self.dynamic.push(index);
                break;
            }
        }
    }

    fn add(&mut self, name: &str, index: usize) {
        let list = if let Some(list) = self.readers.get_mut(name) {
            list
        } else {
            self.readers.entry(name.to_owned()).or_default()
        };
        if list.last() != Some(&index) {
            list.push(index);
        }
    }

    /// 保守覆盖所有回退分支。变量名需间接求值、读取属性或使用 if() 时直接重算。
    fn note(&mut self, index: usize, d: &Declaration) -> bool {
        if d.name.starts_with("--") {
            self.add(&d.name, index);
        }
        // 常见的主题别名只含一个 var(--name)，无需多次查找函数和拆分回退值。
        // 包含转义、回退、嵌套函数等情况继续走通用依赖分析。
        if let Some(name) = d
            .value
            .strip_prefix("var(")
            .and_then(|v| v.strip_suffix(')'))
            && name.starts_with("--")
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        {
            self.add(name, index);
            return true;
        }
        crate::css::variables::all_variable_reads(&d.value, |name| {
            self.add(name, index);
            true
        })
    }
}

impl Styler {
    /// 根以外的媒体声明也可能覆盖局部变量。将这些变量的读者一起纳入，
    /// 避免一个容器改写变量后无条件重新级联全部后代。
    pub(in crate::css) fn media_writes(&self) -> impl Iterator<Item = &str> {
        self.last_match
            .iter()
            .flat_map(|last| last.local.iter())
            .flat_map(|&index| self.rules[index].rule.declarations.iter())
            .map(|decl| decl.name.as_str())
            .filter(|name| name.starts_with("--") && !self.properties.contains_key(*name))
    }

    pub(in crate::css) fn variable_targets(
        &self,
        dom: &Dom,
        root: NodeId,
        names: &FxHashSet<&str>,
    ) -> Option<FxHashSet<NodeId>> {
        if names.iter().any(|name| self.properties.contains_key(*name)) {
            return None;
        }
        // 同一文档反复跨断点时，已有候选桶均已解析，只需查变量名并重新匹配读者。
        // 行内更新限定在局部子树，不能作为整份文档已扫描的依据。
        let whole = root == dom.document;
        let covered = whole && self.variable_coverage.get().is_some_and(|v| v.matches(dom));
        let subtree = (!covered).then(|| dom.subtree(root));
        // 并发使用同一份声明时，宁可退回完整级联也不等待另一个遍历。
        let mut usage = self
            .variables
            .get_or_init(Default::default)
            .try_lock()
            .ok()?;
        if let Some(nodes) = &subtree {
            usage.extend(self, dom, nodes);
            if whole {
                self.variable_coverage
                    .get_or_init(|| DocumentVersion::from(dom));
            }
        }
        let mut indices: FxHashSet<_> = usage.dynamic.iter().copied().collect();
        for &name in names {
            if let Some(list) = usage.readers.get(name) {
                indices.extend(list.iter().copied());
            }
        }
        drop(usage);
        self.affected_nodes(
            dom,
            || subtree.unwrap_or_else(|| dom.subtree(root)),
            indices.into_iter().filter(|&i| self.rules[i].active()),
            None,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::css::{Environment, Origin, Sheet};
    use std::fmt::Write as _;

    fn environment(width: f32) -> Environment {
        Environment {
            width,
            ..Environment::default()
        }
    }

    #[test]
    fn variable_rules_only_index_candidate_buckets_and_expand_after_dom_changes() {
        let mut dom = Dom::new();
        let child = dom.create_element("i");
        dom.append(dom.body, child);
        dom.set_attr(child, "class", "row");
        let mut css = String::from(".row { left:var(--one, var(--x)) }");
        for i in 0..512 {
            writeln!(css, ".other{i} {{ --x: 2px }}").expect("rule");
        }
        let sheet = Sheet::parse(&css);
        let styler = Styler::new(
            &[(Origin::Author, &sheet, dom.document)],
            &environment(500.),
        );
        let names = FxHashSet::from_iter(["--x"]);
        let targets = |dom: &Dom| {
            styler
                .variable_targets(dom, dom.body, &names)
                .expect("targets")
        };
        assert!(styler.variables.get().is_none());
        assert_eq!(targets(&dom), FxHashSet::from_iter([child]));
        assert!(styler.variable_coverage.get().is_none());
        {
            let index = styler.variables.get().expect("index").lock().expect("lock");
            assert_eq!(index.indexed.iter().filter(|&&v| v).count(), 1);
        }
        dom.set_attr(child, "class", "other511");
        assert_eq!(targets(&dom), FxHashSet::from_iter([child]));
        dom.set_attr(child, "class", "absent");
        assert!(targets(&dom).is_empty());
        let next = dom.create_element("b");
        dom.set_attr(next, "class", "other201");
        dom.append(dom.body, next);
        assert_eq!(targets(&dom), FxHashSet::from_iter([next]));
    }

    #[test]
    fn cross_tree_rules_only_force_fallback_for_their_dependencies() {
        let dom = Dom::new();
        let sheet = Sheet::parse(
            "body { left: var(--offset) }
             .unused { right: var(--offset) }
             x-a::part(label), x-b::part(label) { color: var(--label) }",
        );
        let styler = Styler::new(
            &[(Origin::Author, &sheet, dom.document)],
            &environment(500.),
        );
        assert_eq!(styler.cross_tree_rules.len(), 1);
        let offsets = FxHashSet::from_iter(["--offset"]);
        assert_eq!(
            styler.variable_targets(&dom, dom.document, &offsets),
            Some(FxHashSet::from_iter([dom.body]))
        );
        let labels = FxHashSet::from_iter(["--label"]);
        assert!(
            styler
                .variable_targets(&dom, dom.document, &labels)
                .is_none()
        );
        let index = styler.variables.get().expect("index").lock().expect("lock");
        assert_eq!(index.indexed.iter().filter(|&&v| v).count(), 2);
        assert_eq!(index.scans, 1);
    }

    #[test]
    fn newly_enabled_media_rules_keep_dynamic_reads_and_observe_each_stylers_state() {
        let mut dom = Dom::new();
        let child = dom.create_element("i");
        dom.append(dom.body, child);
        dom.take_changes();
        let sheet = Sheet::parse("@media (min-width: 700px) { i { width: attr(data-w px, 1px) } }");
        let small = Styler::new(
            &[(Origin::Author, &sheet, dom.document)],
            &environment(500.),
        );
        let names = FxHashSet::from_iter(["--any"]);
        let targets = |s: &Styler| {
            s.variable_targets(&dom, dom.document, &names)
                .expect("targets")
        };
        assert!(targets(&small).is_empty());
        let mut resized = small.clone();
        for width in [800., 500., 900.] {
            resized
                .set_environment(&environment(width), &dom)
                .expect("media");
            assert_eq!(targets(&resized).contains(&child), width >= 700.);
            assert!(targets(&small).is_empty());
        }
        // 首次扫描及首次启用新桶各一次。来回切换时不再扫描整个文档的候选。
        let index = small.variables.get().expect("index").lock().expect("lock");
        assert_eq!(index.scans, 2);
    }

    #[test]
    fn cloned_documents_with_equal_revisions_do_not_share_match_results_or_coverage() {
        let mut a = Dom::new();
        let child = a.create_element("i");
        a.append(a.body, child);
        let sheet = Sheet::parse(
            ".second { width: var(--x) }
             @media (min-width: 700px) { .first { left: 1px } }",
        );
        let mut styler = Styler::new(&[(Origin::Author, &sheet, a.document)], &environment(500.));
        // 已经分配身份后再克隆，随后两份 DOM 修改不同内容但保留相同版本号。
        let _ = a.style_identity();
        let mut b = a.clone();
        a.set_attr(child, "class", "first");
        b.set_attr(child, "class", "second");
        a.take_changes();
        b.take_changes();
        assert_eq!(a.revision, b.revision);
        let names = FxHashSet::from_iter(["--x"]);
        let targets = |s: &Styler, dom: &Dom| {
            s.variable_targets(dom, dom.document, &names)
                .expect("targets")
        };
        let first = styler
            .set_environment(&environment(800.), &a)
            .expect("first");
        assert!(first.contains(&child));
        assert!(targets(&styler, &a).is_empty());
        let mut other = styler.clone();
        let second = other
            .set_environment(&environment(500.), &b)
            .expect("second");
        assert!(second.is_empty());
        assert!(targets(&other, &b).contains(&child));
        assert!(targets(&styler, &a).is_empty());
    }

    #[test]
    fn scoped_variable_rules_still_require_full_cascade() {
        let dom = Dom::new();
        let sheet = Sheet::parse("@scope (html) { body { color: var(--theme) } }");
        let styler = Styler::new(
            &[(Origin::Author, &sheet, dom.document)],
            &environment(500.),
        );
        let names = FxHashSet::from_iter(["--theme"]);
        assert!(
            styler
                .variable_targets(&dom, dom.document, &names)
                .is_none()
        );
    }
}
