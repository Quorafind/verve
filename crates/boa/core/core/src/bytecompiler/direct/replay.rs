//! 只保存字节码发射用得到的绑定信息。所有位置来自首轮完整检查，绝不跨树使用语义 ID。
use super::*;
use oxc_syntax::symbol::SymbolFlags as Flags;

#[derive(Clone, Copy)]
struct Binding {
    start: u32,
    len: u16,
    captured: bool,
    kind: Kind,
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Constant,
    Lexical,
    Variable,
    Initialized,
}

#[derive(Clone, Copy)]
pub(super) struct Layout {
    first: u32,
    count: u16,
    pub(super) environment: bool,
    pub(super) self_name: bool,
}

struct Entry {
    bytes: OS,
    layout: Layout,
}

#[derive(Default)]
pub(super) struct Table {
    entries: Box<[Entry]>,
    bindings: Box<[Binding]>,
}

#[derive(Clone, Copy)]
enum State {
    Eligible,
    Environment,
    Excluded,
}

/// 与函数边界索引共用首轮作用域遍历。后续子作用域可能让外层函数失去资格，
/// 因此只暂存候选函数编号，遍历结束后再为合格的函数分配绑定。
pub(super) struct Candidates {
    states: Vec<State>,
    functions: Vec<ScopeId>,
}

impl Candidates {
    pub(super) fn new(len: usize) -> Self {
        Self {
            states: vec![State::Eligible; len],
            functions: Vec::with_capacity(len / 2),
        }
    }

    pub(super) fn inspect(&mut self, semantic: &Semantic<'_>, id: ScopeId, immediate: bool) {
        let scopes = semantic.scoping();
        let flags = scopes.scope_flags(id);
        let nodes = semantic.nodes();
        let node = scopes.get_node_id(id);
        if flags.is_function() {
            // 立即调用的函数不会创建延迟桩，外层也需要它的完整语义来就地发射。
            if !immediate {
                if !flags.is_constructor() && !flags.contains_direct_eval() {
                    self.functions.push(id);
                }
                let method = match nodes.parent_kind(node) {
                    AstKind::ObjectProperty(p) => p.method || p.kind != o::PropertyKind::Init,
                    AstKind::MethodDefinition(_) => true,
                    _ => false,
                };
                if !method {
                    return;
                }
            }
        } else if flags.is_block()
            && scopes.get_bindings(id).is_empty()
            && !matches!(nodes.kind(node), AstKind::Class(_))
        {
            return;
        }
        // 普通子函数独立延迟。只有最近的函数需要为该块、动态环境或方法保留完整分析。
        if let Some(parent) = scopes.scope_parent_id(id)
            && let Some(owner) = scopes
                .scope_ancestors(parent)
                .find(|&s| scopes.scope_flags(s).is_function())
        {
            self.states[owner.index()] = State::Excluded;
        }
    }
}

impl Table {
    pub(super) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub(super) fn find(&self, bytes: OS) -> Option<Layout> {
        let pos = self
            .entries
            .binary_search_by_key(&bytes.start, |e| e.bytes.start)
            .ok()?;
        let entry = &self.entries[pos];
        (entry.bytes == bytes).then_some(entry.layout)
    }

    pub(super) fn build(
        semantic: &Semantic<'_>,
        facts: &scopes::ScopeFacts,
        candidates: Candidates,
        captured: &[bool],
    ) -> Self {
        let scopes = semantic.scoping();
        let nodes = semantic.nodes();
        let Candidates {
            mut states,
            functions,
        } = candidates;
        if functions.is_empty() {
            return Self::default();
        }
        // 反向标记稀疏的作用域事实，避免给每个函数查两次哈希表。
        for id in &facts.environments {
            if matches!(states[id.index()], State::Eligible) {
                states[id.index()] = State::Environment;
            }
        }
        for id in &facts.arguments {
            states[id.index()] = State::Excluded;
        }
        let mut entries = Vec::with_capacity(functions.len());
        let mut bindings = Vec::with_capacity(scopes.symbols_len() / 2);
        for id in functions {
            let state = states[id.index()];
            if matches!(state, State::Excluded) || facts.has_annex_in(id) {
                continue;
            }
            let node = scopes.get_node_id(id);
            let kind = nodes.kind(node);
            let params = match kind {
                AstKind::Function(f) => &f.params,
                AstKind::ArrowFunctionExpression(f) => &f.params,
                _ => continue,
            };
            if params.rest.is_some()
                || params
                    .items
                    .iter()
                    .any(|p| p.initializer.is_some() || !p.pattern.is_binding_identifier())
            {
                continue;
            }
            let bytes = kind.span();
            let first = bindings.len();
            // 表达式的自引用位于形参作用域以外，不能将其混入局部绑定。
            let self_name = matches!(kind, AstKind::Function(f) if !f.is_declaration()
            && f.id.as_ref().is_some_and(|id| id.symbol_id.get().is_none_or(|symbol| {
                !scopes.get_resolved_reference_ids(symbol).is_empty()
            })));
            let mut count = scopes.get_bindings(id).len();
            if count > usize::from(u16::MAX) {
                continue;
            }
            for symbol in scopes.iter_bindings_in(id) {
                let name = scopes.symbol_name(symbol);
                let span = scopes.symbol_span(symbol);
                let bits = scopes.symbol_flags(symbol);
                if bits.contains(Flags::FunctionExpression) {
                    count -= 1;
                    continue;
                }
                // 转义标识符不能直接取源码当作规范化后的名字。
                if span.start < bytes.start
                    || span.end > bytes.end
                    || span.size() > u32::from(u16::MAX)
                    || span.size() as usize != name.len()
                    || bits.intersects(Flags::Class | Flags::CatchVariable)
                {
                    break;
                }
                let kind = if bits.contains(Flags::ConstVariable) {
                    Kind::Constant
                } else if bits.is_block_scoped() {
                    Kind::Lexical
                } else if bits.is_function() || span.start < params.span.end {
                    Kind::Initialized
                } else {
                    Kind::Variable
                };
                bindings.push(Binding {
                    start: span.start - bytes.start,
                    len: span.size() as u16,
                    captured: captured[symbol.index()],
                    kind,
                });
            }
            if bindings.len() - first != count {
                bindings.truncate(first);
                continue;
            }
            entries.push(Entry {
                bytes,
                layout: Layout {
                    first: first as u32,
                    count: count as u16,
                    self_name,
                    environment: matches!(state, State::Environment),
                },
            });
        }
        if !entries.is_sorted_by_key(|e| e.bytes.start) {
            entries.sort_unstable_by_key(|e| e.bytes.start);
        }
        Self {
            entries: entries.into_boxed_slice(),
            bindings: bindings.into_boxed_slice(),
        }
    }
}

impl Layout {
    fn bindings<'c>(self, cx: &'c Cx<'_, '_>) -> impl Iterator<Item = (Binding, &'c str)> {
        let table = &cx
            .unit
            .frame
            .index
            .as_ref()
            .expect("复用需要原始索引")
            .replay;
        let start = self.first as usize;
        table.bindings[start..start + self.count as usize]
            .iter()
            .map(|&b| {
                let pos = b.start as usize;
                (b, &cx.source[pos..pos + usize::from(b.len)])
            })
    }

    pub(super) fn scope(
        self,
        compiler: &mut ByteCompiler<'_>,
        cx: &Cx<'_, '_>,
        arrow: bool,
    ) -> Scope {
        let scope = Scope::new(compiler.lexical_scope.clone(), true);
        if arrow {
            scope.mark_arrow();
        }
        for (binding, name) in self.bindings(cx) {
            let sym = compiler.ox_sym(name);
            let key = sym.to_js_string(compiler.interner());
            let access = binding.captured.then(|| key.clone());
            if binding.kind == Kind::Constant {
                scope.create_immutable_binding_with_sym(sym, key, true);
            } else {
                scope.create_mutable_binding_with_sym(sym, key, binding.kind != Kind::Lexical);
            }
            if let Some(key) = access {
                scope.access_binding(&key, true);
            }
        }
        scope.reorder_binding_indices();
        scope
    }

    pub(super) fn init_vars(self, compiler: &mut ByteCompiler<'_>, cx: &Cx<'_, '_>) {
        let mut scratch = None;
        for (binding, name) in self.bindings(cx) {
            if binding.kind == Kind::Variable {
                compiler.ox_init_undefined_var(name, &mut scratch);
            }
        }
        if let Some(value) = scratch {
            compiler.register_allocator.dealloc(value);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn captured_constants_keep_their_kind_and_compact_layout() {
        let src = "function outer(a){const shared=a;let local=2;return ()=>shared+this.x}";
        with_program(src, SourceType::script(), 0, true, |cx| {
            let index = cx.unit.frame.index.as_ref().unwrap();
            let layout = index.replay.find(OS::new(0, src.len() as u32)).unwrap();
            assert!(layout.environment);
            assert_eq!(size_of::<Binding>(), 8);
            let mut seen = 0;
            for (binding, name) in layout.bindings(cx) {
                assert_eq!(binding.captured, index.escapes(binding.start));
                assert_eq!(binding.captured, name == "shared");
                assert_eq!(binding.kind == Kind::Constant, name == "shared");
                seen += 1;
            }
            assert_eq!(seen, 3);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn environment_does_not_reenable_an_excluded_outer_scope() {
        let src = "function outer(){if(this.x){let x=1;return ()=>this.y+x}}";
        with_program(src, SourceType::script(), 0, true, |cx| {
            let index = cx.unit.frame.index.as_ref().unwrap();
            assert!(index.replay.find(OS::new(0, src.len() as u32)).is_none());
            let child = src.find("()=>").unwrap() as u32;
            assert!(
                index
                    .replay
                    .find(OS::new(child, src.len() as u32 - 2))
                    .is_some()
            );
            Ok(())
        })
        .unwrap();
    }
}
