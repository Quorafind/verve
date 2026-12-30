//! 同一段已校验源码只建一次表。所有延迟函数共享纯位置数据，不保存 Oxc 节点和分配区。
use super::*;
use boa_parser::{INDEX_METRICS, INDEX_ON};
use oxc_parser::seek::{Boundary, Cursor};

pub(super) struct Index {
    bodies: Rc<[Boundary]>,
    // 预扫描命中的体仍需在第一次真正调用时完成语义检查。
    summaries: Box<[u32]>,
    // 按原始声明的字节位置恢复跨函数引用，避免为每层嵌套复制一份自由变量列表。
    escaped: Box<[u32]>,
    arguments: Box<[u32]>,
    environments: Box<[u32]>,
}

fn sorted(mut offsets: Vec<u32>) -> Box<[u32]> {
    offsets.sort_unstable();
    offsets.dedup();
    offsets.into_boxed_slice()
}

impl Frame {
    pub(in super::super) fn build_index(
        &mut self,
        semantic: &Semantic<'_>,
        facts: &scopes::ScopeFacts,
    ) {
        if !self.ranges || self.checked || !INDEX_ON.get() {
            return;
        }
        let scopes = semantic.scoping();
        let nodes = semantic.nodes();
        let mut bodies = Vec::new();
        let mut enclosing_end = 0;
        for scope in scopes.scope_descendants_from_root() {
            let flags = scopes.scope_flags(scope);
            if !flags.is_function() {
                continue;
            }
            let node = scopes.get_node_id(scope);
            let kind = nodes.kind(node);
            let span = kind.span();
            // 补解预扫描体时可能存在外部包装，只记录根函数内的真实子节点。
            if self.root.is_some()
                && (span.start <= self.fragment.start || span.end > self.fragment.end)
            {
                continue;
            }
            // 作用域按构建顺序遍历。最外层待编译的函数本身只会作为重解根，
            // 无需跳过。立即执行的包装函数也不会触发对子函数的这轮重解。
            if span.start >= enclosing_end {
                if !direct_call(semantic, node) {
                    enclosing_end = span.end;
                }
                continue;
            }
            if flags.contains_direct_eval() {
                continue;
            }
            let body = match kind {
                AstKind::Function(f) => {
                    if f.has_use_strict_directive()
                        || matches!(nodes.parent_kind(node), AstKind::MethodDefinition(m) if m.kind.is_constructor())
                    {
                        continue;
                    }
                    let Some(body) = f.body.as_ref() else {
                        continue;
                    };
                    body.span
                }
                AstKind::ArrowFunctionExpression(f) if !f.has_use_strict_directive() => {
                    f.body.span()
                }
                _ => continue,
            };
            if body.end != span.end
                || body.end.saturating_sub(body.start) < 3
                || direct_call(semantic, node)
            {
                continue;
            }
            bodies.push(Boundary {
                function: self.absolute(span.start),
                body: OS::new(self.absolute(body.start), self.absolute(body.end)),
            });
        }
        if bodies.is_empty() {
            return;
        }
        if !bodies.is_sorted_by_key(|entry| entry.function) {
            bodies.sort_unstable_by_key(|entry| entry.function);
        }
        let mut escaped = Vec::new();
        for symbol in scopes.symbol_ids() {
            let scope = scopes.symbol_scope_id(symbol);
            if scope == scopes.root_scope_id() {
                continue;
            }
            let start = scopes.symbol_span(symbol).start;
            if self.root.is_some() && start < self.fragment.start {
                continue;
            }
            if scopes::has_escaping_reference(semantic, scope, symbol) {
                escaped.push(self.absolute(start));
            }
        }
        let positions = |ids: &rustc_hash::FxHashSet<ScopeId>| {
            sorted(
                ids.iter()
                    .filter_map(|&id| {
                        let start = nodes.kind(scopes.get_node_id(id)).span().start;
                        (self.root.is_none() || start >= self.fragment.start)
                            .then(|| self.absolute(start))
                    })
                    .collect(),
            )
        };
        let index = Index {
            bodies: bodies.into(),
            summaries: self
                .summaries
                .iter()
                .map(|s| self.absolute(s.start))
                .collect(),
            escaped: sorted(escaped),
            arguments: positions(&facts.arguments),
            environments: positions(&facts.environments),
        };
        let mut values = INDEX_METRICS.get();
        values[0] += index.bodies.len() as u64;
        values[1] += index.bytes() as u64;
        INDEX_METRICS.set(values);
        self.index = Some(Rc::new(index));
    }

    pub(in super::super) fn captured(&self, local: u32) -> bool {
        self.checked
            && self
                .index
                .as_ref()
                .is_some_and(|index| index.escaped.binary_search(&self.absolute(local)).is_ok())
    }

    pub(in super::super) fn implicit(
        &self,
        cx: &Cx<'_, '_>,
        scope: ScopeId,
        arguments: bool,
    ) -> bool {
        if !self.checked {
            return false;
        }
        let Some(index) = &self.index else {
            return false;
        };
        let positions = if arguments {
            &index.arguments
        } else {
            &index.environments
        };
        let start = cx
            .semantic
            .nodes()
            .kind(cx.scoping().get_node_id(scope))
            .span()
            .start;
        positions.binary_search(&self.absolute(start)).is_ok()
    }
}

impl Index {
    fn bytes(&self) -> usize {
        // 两个 Rc 的引用计数各占两个 usize。分配器自身开销单独由内存版测量。
        size_of::<Self>()
            + 4 * size_of::<usize>()
            + size_of_val(&*self.bodies)
            + size_of_val(&*self.summaries)
            + size_of_val(&*self.escaped)
            + size_of_val(&*self.arguments)
            + size_of_val(&*self.environments)
    }

    pub(super) fn was_summary(&self, start: u32) -> bool {
        self.summaries.binary_search(&start).is_ok()
    }

    pub(super) fn replay<'a>(
        &self,
        parser: oxc_parser::Parser<'a>,
        offset: i64,
        fragment: OS,
    ) -> oxc_parser::ParserReturn<'a> {
        // 叶函数不需要分配跳转游标。跳过本函数自身，查下一项是否落在片段内。
        let start = i64::from(fragment.start) + offset;
        let end = i64::from(fragment.end) + offset;
        let next = self
            .bodies
            .partition_point(|b| i64::from(b.function) <= start);
        if self
            .bodies
            .get(next)
            .is_none_or(|b| i64::from(b.function) >= end)
        {
            return parser.parse();
        }
        let cursor = Cursor::new(
            Rc::clone(&self.bodies),
            offset,
            fragment.start,
            fragment.end,
        );
        let (parsed, hits) = parser.parse_indexed(cursor);
        let mut values = INDEX_METRICS.get();
        values[2] += hits.len() as u64;
        values[3] += hits.iter().map(|s| u64::from(s.end - s.start)).sum::<u64>();
        INDEX_METRICS.set(values);
        parsed
    }
}
