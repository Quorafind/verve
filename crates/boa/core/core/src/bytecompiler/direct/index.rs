//! 按完整源码的 UTF-8 字节位置记录嵌套函数边界和作用域信息。
//! 冷函数共享这份索引，不保存 Oxc 节点、语义表或分配区。
use super::*;
use oxc_parser::seek::{Boundary, Cursor};

pub(super) struct Index {
    bodies: Rc<[Boundary]>,
    pub(super) replay: replay::Table,
    escaped: Box<[u32]>,
    arguments: Box<[u32]>,
    environments: Box<[u32]>,
    has_annex: bool,
}

fn sorted(mut offsets: Vec<u32>) -> Box<[u32]> {
    offsets.sort_unstable();
    offsets.dedup();
    offsets.into_boxed_slice()
}

impl Index {
    pub(super) fn build(semantic: &Semantic<'_>, facts: &scopes::ScopeFacts) -> Option<Rc<Self>> {
        let scopes = semantic.scoping();
        if scopes.scopes_len() == 1 {
            return None;
        }
        let nodes = semantic.nodes();
        let mut bodies = Vec::new();
        let mut enclosing_end = 0;
        let mut candidates = replay::Candidates::new(scopes.scopes_len());
        for scope in scopes.scope_descendants_from_root() {
            let flags = scopes.scope_flags(scope);
            if !flags.is_function() {
                candidates.inspect(semantic, scope, false);
                continue;
            }
            let node = scopes.get_node_id(scope);
            let kind = nodes.kind(node);
            let immediate = preparse::direct_call(semantic, node);
            candidates.inspect(semantic, scope, immediate);
            let span = kind.span();
            // 最外层延迟函数只会作为补解析根，索引仅需记录其内部的函数。
            // 立即调用的包装函数当场生成字节码，不产生这一层补解析。
            if span.start >= enclosing_end {
                if !immediate {
                    enclosing_end = span.end;
                }
                continue;
            }
            if immediate || flags.contains_direct_eval() {
                continue;
            }
            // 严格指令影响函数头的处理，构造器还需遍历 this 赋值预估实例属性。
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
            if body.end != span.end || body.size() < 3 {
                continue;
            }
            // 出现首个可跳过函数后才为边界预留空间，平铺脚本无需分配。
            if bodies.is_empty() {
                bodies.reserve(scopes.scopes_len() / 4);
            }
            bodies.push(Boundary {
                function: span.start,
                body,
            });
        }
        // 仅包含立即调用的包装函数或块时，没有延迟桩需要读取捕获索引。
        if enclosing_end == 0 {
            return None;
        }
        // 每个声明只存一次。若深层闭包使用祖先变量，跳过中间函数体也不能丢掉捕获。
        let mut escaped = Vec::new();
        // 按当前语义表的符号编号暂存捕获位，摘要命中后不再逐绑定二分。
        let mut captured = vec![false; scopes.symbols_len()];
        for symbol in scopes.symbol_ids() {
            let scope = scopes.symbol_scope_id(symbol);
            if scope != scopes.root_scope_id()
                && scopes::has_escaping_reference(semantic, scope, symbol)
            {
                captured[symbol.index()] = true;
                escaped.push(scopes.symbol_span(symbol).start);
            }
        }
        let replay = replay::Table::build(semantic, facts, candidates, &captured);
        drop(captured);
        if bodies.is_empty() && replay.is_empty() {
            return None;
        }
        if !bodies.is_sorted_by_key(|entry| entry.function) {
            bodies.sort_unstable_by_key(|entry| entry.function);
        }
        let positions = |ids: &rustc_hash::FxHashSet<ScopeId>| {
            sorted(
                ids.iter()
                    .map(|&id| nodes.kind(scopes.get_node_id(id)).span().start)
                    .collect(),
            )
        };
        Some(Rc::new(Self {
            replay,
            bodies: bodies.into(),
            escaped: sorted(escaped),
            arguments: positions(&facts.arguments),
            environments: positions(&facts.environments),
            has_annex: facts.has_annex(),
        }))
    }

    pub(super) fn cursor(&self, bytes: OS) -> Option<Cursor> {
        // 二分排除当前函数本身。叶函数不分配游标。
        let next = self.bodies.partition_point(|b| b.function <= bytes.start);
        if self.bodies.get(next)?.function >= bytes.end {
            return None;
        }
        Some(Cursor::new(
            Rc::clone(&self.bodies),
            i64::from(bytes.start),
            0,
            bytes.size(),
        ))
    }

    pub(super) fn can_reuse_facts(&self) -> bool {
        // Annex B 的块函数需要在新的局部作用域里重新找到对应符号。
        !self.has_annex
    }

    pub(super) fn escapes(&self, start: u32) -> bool {
        self.escaped.binary_search(&start).is_ok()
    }
}

impl preparse::Frame {
    pub(super) fn captured(&self, local: u32) -> bool {
        self.bytes.is_some()
            && self
                .index
                .as_ref()
                .is_some_and(|index| index.escapes(self.absolute(local)))
    }

    pub(super) fn implicit(&self, cx: &Cx<'_, '_>, scope: ScopeId, arguments: bool) -> bool {
        let (Some(_), Some(index)) = (self.bytes, &self.index) else {
            return false;
        };
        let positions = if arguments {
            &index.arguments
        } else {
            &index.environments
        };
        if positions.is_empty() {
            return false;
        }
        let start = cx
            .full()
            .nodes()
            .kind(cx.scoping().get_node_id(scope))
            .span()
            .start;
        positions.binary_search(&self.absolute(start)).is_ok()
    }
}
