//! 使用原生 Oxc 节点生成 Boa 字节码。临时语法树和语义表仅活到本次发射结束。
mod access;
mod assignment;
mod bindings;
mod calls;
mod classes;
mod expressions;
mod functions;
mod index;
mod literals;
mod loops;
mod modules;
mod operators;
mod positions;
mod preparse;
mod replay;
mod scopes;
mod scripts;
mod statements;
mod try_stmt;
mod validate;

use super::*;
use crate::{Context, JsResult};
use boa_ast as b;
use oxc_ast::{AstKind, ast as o};
use oxc_semantic::{Semantic, SemanticBuilder};
use oxc_span::{GetSpan, SourceType, Span as OS};
use oxc_syntax::{node::NodeId, scope::ScopeId};
use std::{path::PathBuf, rc::Rc};

struct Unit {
    coords: Rc<positions::Coordinates>,
    frame: preparse::Frame,
    facts: scopes::ScopeFacts,
}

struct Cx<'p, 'a> {
    unit: &'p Unit,
    source: &'p str,
    program: &'p o::Program<'a>,
    semantic: Option<&'p Semantic<'a>>,
    identifier: u32,
}

// 用解析后的实际占用估算表容量。只看源码长度会为长注释、长字符串过度预留。
// 容量是提示，低估时 Oxc 自行扩容。超大分配区保留精确计数以控制峰值。
fn semantic_builder<'a>(bytes: usize) -> SemanticBuilder<'a> {
    let builder = SemanticBuilder::new_compiler()
        .with_build_nodes(true)
        .with_check_syntax_error(true);
    if bytes > 32 * 1024 * 1024 {
        return builder;
    }
    let n = bytes as u32;
    // 大树上过量预留作用域的成本较高，按较低密度预留。小树保留增长余量。
    let (node, scope, symbol, reference) = if bytes > 8 * 1024 * 1024 {
        (58, 4096, 1152, 240)
    } else {
        (50, 1408, 704, 192)
    };
    builder.with_stats(oxc_semantic::Stats::new(
        8 + n / node,
        2 + n / scope,
        2 + n / symbol,
        4 + n / reference,
    ))
}

fn with_program<T>(
    text: &str,
    source_type: SourceType,
    identifier: u32,
    lazy: bool,
    emit: impl FnOnce(&Cx<'_, '_>) -> JsResult<T>,
) -> JsResult<T> {
    // 首块限制为 1 MiB。后续块按需倍增，避免从最小块开始不断换块。
    let arena = oxc_allocator::Allocator::with_capacity(text.len().saturating_mul(3).min(1 << 20));
    let parsed = oxc_parser::Parser::new(&arena, text, source_type).parse();
    if let Some(error) = parsed.diagnostics.first() {
        return Err(crate::JsNativeError::syntax()
            .with_message(error.to_string())
            .into());
    }
    if parsed.panicked {
        return Err(crate::JsNativeError::syntax()
            .with_message("Invalid JavaScript source")
            .into());
    }
    let program = arena.alloc(parsed.program);
    let checked = semantic_builder(arena.used_bytes()).build(program);
    if let Some(error) = checked.diagnostics.first() {
        return Err(crate::JsNativeError::syntax()
            .with_message(error.to_string())
            .into());
    }
    let semantic = checked.semantic;
    let facts = scopes::ScopeFacts::new(&semantic, true)?;
    let mut frame = preparse::Frame::default();
    if lazy {
        frame.index = index::Index::build(&semantic, &facts);
    }
    let unit = Unit {
        coords: Rc::new(positions::Coordinates::new(text)),
        frame,
        facts,
    };
    emit(&Cx {
        unit: &unit,
        source: text,
        program,
        semantic: Some(&semantic),
        identifier,
    })
}

impl<'a> Cx<'_, 'a> {
    // 完整路径允许访问当前语义表。摘要路径只使用新树上的函数和首轮绑定布局。
    fn full(&self) -> &Semantic<'a> {
        self.semantic.expect("此编译路径需要完整语义表")
    }

    fn in_with(&self, kind: AstKind<'_>) -> bool {
        self.unit.frame.in_with
            || self.semantic.is_some_and(|s| {
                s.nodes()
                    .ancestor_kinds(kind.node_id())
                    .any(|k| matches!(k, AstKind::WithStatement(_)))
            })
    }

    fn scoping(&self) -> &oxc_semantic::Scoping {
        self.full().scoping()
    }
    fn pos(&self, byte: u32) -> Position {
        self.unit.coords.pos(self.unit.frame.absolute(byte))
    }
    fn span(&self, span: OS) -> b::Span {
        b::Span::new(self.pos(span.start), self.pos(span.end))
    }
    fn range(&self, span: OS) -> LinearSpan {
        LinearSpan::new(
            self.unit
                .coords
                .linear(self.unit.frame.absolute(span.start)),
            self.unit.coords.linear(self.unit.frame.absolute(span.end)),
        )
    }
    #[cold]
    #[track_caller]
    fn fail(&self, span: OS, reason: &str) -> ! {
        panic!(
            "Oxc 直编失败 {reason}，源编号 {}，{} (byte {})",
            self.identifier,
            self.pos(span.start),
            span.start
        )
    }
}

pub(crate) fn script(
    text: &str,
    source: SourceText,
    path: Option<PathBuf>,
    root: Scope,
    context: &mut Context,
) -> JsResult<HeapBox<CodeBlock>> {
    let lazy = context.lazy_compile();
    with_program(
        text,
        SourceType::script(),
        context.next_parser_identifier(),
        lazy,
        |cx| scripts::compile_script(cx, source, path, root, lazy, context),
    )
}

pub(crate) fn module(
    text: &str,
    source: SourceText,
    path: Option<PathBuf>,
    root: Scope,
    context: &mut Context,
) -> JsResult<(crate::module::ModuleCode, crate::module::CompiledModule)> {
    let lazy = context.lazy_compile();
    with_program(
        text,
        SourceType::mjs(),
        context.next_parser_identifier(),
        lazy,
        |cx| modules::compile_module(cx, source, path, root, lazy, context),
    )
}

#[derive(Clone)]
pub(crate) struct Deferred {
    body: preparse::Body,
    constructor: Option<Box<classes::Constructor>>,
    method: bool,
    strict: bool,
    variable: Scope,
    lexical: Scope,
    interner: usize,
}

impl std::fmt::Debug for Deferred {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Deferred")
            .field("strict", &self.strict)
            .finish_non_exhaustive()
    }
}

impl Deferred {
    pub(crate) fn parsed_with(&self, interner: &Interner) -> bool {
        self.interner == interner.id()
    }
    pub(crate) fn compile(
        self,
        info: &SourceInfo,
        eager: bool,
        interner: &mut Interner,
        heap: &mut boa_heap::Heap,
    ) -> Result<HeapBox<CodeBlock>, &'static str> {
        // 名称、路径和源码由字节码桩统一持有，只有真正调用时才取出。
        let source = info.text_spanned().source_text();
        self.body
            .materialize(&source, self.strict, !eager, |cx, node| {
                if let Some(constructor) = self.constructor {
                    return ByteCompiler::ox_compile_constructor(
                        cx,
                        node,
                        *constructor,
                        info.function_name().clone(),
                        self.variable,
                        self.lexical,
                        source.clone(),
                        info.map().path().clone(),
                        !eager,
                        interner,
                        heap,
                    );
                }
                ByteCompiler::ox_compile_function(
                    cx,
                    node,
                    info.function_name().clone(),
                    self.method,
                    self.strict,
                    self.variable,
                    self.lexical,
                    source.clone(),
                    info.map().path().clone(),
                    !eager,
                    interner,
                    heap,
                )
            })
    }
}

impl ByteCompiler<'_> {
    fn ox_sym(&mut self, name: &str) -> Sym {
        self.interner.get_or_intern(name)
    }
    fn ox_name(&mut self, name: &str) -> JsString {
        self.ox_sym(name).to_js_string(self.interner())
    }
    fn ox_string(&mut self, text: &str, lone_surrogates: bool) -> JsString {
        if !lone_surrogates {
            return self.ox_name(text);
        }
        let mut rest = text;
        let mut units = Vec::with_capacity(text.len());
        while let Some((left, right)) = rest.split_once('\u{fffd}') {
            units.extend(left.encode_utf16());
            let (hex, tail) = right.split_at(4);
            units.push(u16::from_str_radix(hex, 16).expect("Oxc 孤立代理项编码"));
            rest = tail;
        }
        units.extend(rest.encode_utf16());
        JsString::from(units.as_slice())
    }
    fn ox_private(&mut self, cx: &Cx<'_, '_>, name: &o::PrivateIdentifier<'_>) -> PrivateName {
        PrivateName::new(self.ox_sym(name.name.as_str()), cx.span(name.span))
    }
    fn ox_bind(&mut self, op: BindingOpcode, name: &str, value: &Register) {
        let name = self.ox_name(name);
        self.emit_binding(op, name, value);
    }
    fn ox_const_register(&self, binding: &IdentifierReference) -> Option<u32> {
        // 仅已初始化的非局部 const 会进入缓存。with 内须按运行时环境解析。
        if self.in_with || binding.local() || self.const_binding_cache.is_empty() {
            return None;
        }
        self.const_binding_cache.get(&binding.locator()).copied()
    }
    fn ox_read(&mut self, name: &str, dst: &Register) {
        let name = self.ox_name(name);
        let binding = self.lexical_scope.get_identifier_reference(name);
        if let Some(reg) = self.ox_const_register(&binding) {
            self.bytecode.emit_move(dst.variable(), reg.into());
        } else {
            let index = self.get_binding(&binding);
            self.emit_binding_access(BindingAccessOpcode::GetName, &index, dst);
        }
    }
    #[allow(clippy::too_many_arguments)]
    fn ox_defer(
        &mut self,
        cx: &Cx<'_, '_>,
        node: AstKind<'_>,
        name: JsString,
        length: u32,
        strict: bool,
        arrow: bool,
        method: bool,
        async_: bool,
        generator: bool,
        span: OS,
    ) -> u32 {
        use crate::vm::{LazyCode, source_info::SourceMap};
        let params = match node {
            AstKind::Function(f) => &f.params,
            AstKind::ArrowFunctionExpression(f) => &f.params,
            _ => cx.fail(span, "延迟编译目标必须是函数"),
        };
        let info = SourceInfo::new(
            SourceMap::empty(self.source_path.clone()),
            name,
            SpannedSourceText::new(self.source_text(), Some(cx.range(span))),
        );
        let mut code = CodeBlock::with_source_info(info, length, strict);
        let mut flags = code.flags.get();
        flags.set(CodeBlockFlags::IS_ASYNC, async_);
        flags.set(CodeBlockFlags::IS_GENERATOR, generator);
        flags.set(
            CodeBlockFlags::HAS_PROTOTYPE_PROPERTY,
            !arrow && !method && !async_ && !generator,
        );
        code.flags.set(flags);
        if arrow {
            code.this_mode = ThisMode::Lexical;
        }
        code.parameter_length = (params.items.len() + usize::from(params.rest.is_some())) as u32;
        code.lazy = Some(Box::new(LazyCode::direct(Deferred {
            body: preparse::Body::capture(cx, node, span, method),
            constructor: None,
            method,
            strict,
            variable: self.variable_scope.clone(),
            lexical: self.lexical_scope.clone(),
            interner: self.interner.id(),
        })));
        let stub = HeapBox::new_in(code, self.heap);
        self.push_function_to_constants(stub)
    }
}
