//! 只在基准副本中组装。支持按节点保留语法树的对照组和按源码范围重建的预解析组。
mod access;
mod assignment;
mod bindings;
mod calls;
mod classes;
mod expressions;
mod functions;
mod literals;
mod loops;
mod modules;
mod operators;
#[path = "../preparse/mod.rs"]
mod preparse;
mod scopes;
mod scripts;
mod statements;
mod try_stmt;

use super::*;
use crate::{Context, JsResult};
use boa_ast as b;
use oxc_ast::{AstKind, ast as o};
use oxc_semantic::{Semantic, SemanticBuilder};
use oxc_span::{GetSpan, SourceType, Span as OS};
use oxc_syntax::{node::NodeId, scope::ScopeId};
use std::{path::PathBuf, rc::Rc, time::Instant};

// 这里只复用 UTF-8 字节位置到行列和 UTF-16 偏移的映射。
#[path = "../adapter/positions.rs"]
mod positions;

struct Input {
    source: Box<str>,
    arena: oxc_allocator::Allocator,
}

struct Parsed<'a> {
    program: &'a o::Program<'a>,
    semantic: Semantic<'a>,
}

self_cell::self_cell! {
    struct Syntax {
        owner: Input,
        #[not_covariant]
        dependent: Parsed,
    }
}

struct Unit {
    syntax: Syntax,
    coords: Rc<positions::Coordinates>,
    frame: preparse::Frame,
    facts: scopes::ScopeFacts,
    identifier: u32,
}

struct Cx<'p, 'a> {
    unit: &'p Rc<Unit>,
    source: &'p str,
    program: &'p o::Program<'a>,
    semantic: &'p Semantic<'a>,
    identifier: u32,
}

fn metric(index: usize, amount: u64) {
    let mut values = boa_parser::DIRECT_METRICS.get();
    values[index] += amount;
    boa_parser::DIRECT_METRICS.set(values);
}

impl Unit {
    fn parse(
        source: Box<str>,
        source_type: SourceType,
        identifier: u32,
        mut frame: preparse::Frame,
        coords: Option<Rc<positions::Coordinates>>,
    ) -> JsResult<Rc<Self>> {
        let start = Instant::now();
        let syntax = Syntax::try_new(
            Input {
                source,
                arena: oxc_allocator::Allocator::default(),
            },
            |input| {
                let parsed = frame.parse(input, source_type);
                if parsed.panicked || !parsed.diagnostics.is_empty() {
                    return Err(crate::JsNativeError::syntax()
                        .with_message(format!("Oxc {:?}", parsed.diagnostics.first())));
                }
                let program = input.arena.alloc(parsed.program);
                let checked = SemanticBuilder::new_compiler()
                    .with_build_nodes(true)
                    // 完整校验过的片段可能引用外层私名和 super。重建时只重新建立局部绑定。
                    .with_check_syntax_error(!frame.checked_fragment())
                    .build(program);
                if let Some(error) = checked.diagnostics.first() {
                    return Err(crate::JsNativeError::syntax().with_message(error.to_string()));
                }
                Ok(Parsed {
                    program,
                    semantic: checked.semantic,
                })
            },
        )?;
        if frame.is_top_level() {
            metric(1, start.elapsed().as_nanos() as u64);
        }
        let setup = Instant::now();
        let facts = syntax.with_dependent(|_, parsed| scopes::ScopeFacts::new(&parsed.semantic));
        #[cfg(feature = "oxc-index")]
        syntax.with_dependent(|_, parsed| frame.build_index(&parsed.semantic, &facts));
        let coords = coords
            .unwrap_or_else(|| Rc::new(positions::Coordinates::new(&syntax.borrow_owner().source)));
        if frame.is_top_level() {
            metric(2, setup.elapsed().as_nanos() as u64);
        }
        preparse::unit_created();
        Ok(Rc::new(Self {
            syntax,
            coords,
            frame,
            facts,
            identifier,
        }))
    }

    fn with<T>(self: &Rc<Self>, f: impl FnOnce(&Cx<'_, '_>) -> T) -> T {
        self.syntax.with_dependent(|input, parsed| {
            f(&Cx {
                unit: self,
                source: &input.source,
                program: parsed.program,
                semantic: &parsed.semantic,
                identifier: self.identifier,
            })
        })
    }
}

impl Cx<'_, '_> {
    fn scoping(&self) -> &oxc_semantic::Scoping {
        self.semantic.scoping()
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
    let unit = Unit::parse(
        text.into(),
        SourceType::script(),
        context.next_parser_identifier(),
        preparse::Frame::top(context.lazy_compile()),
        None,
    )?;
    let start = Instant::now();
    let result = unit.with(|cx| {
        scripts::compile_script(cx, source, path, root, context.lazy_compile(), context)
    })?;
    metric(3, start.elapsed().as_nanos() as u64);
    metric(0, 1);
    Ok(result)
}

pub(crate) fn module(
    text: &str,
    source: SourceText,
    path: Option<PathBuf>,
    root: Scope,
    context: &mut Context,
) -> JsResult<(crate::module::ModuleCode, crate::module::CompiledModule)> {
    let unit = Unit::parse(
        text.into(),
        SourceType::mjs(),
        context.next_parser_identifier(),
        preparse::Frame::top(context.lazy_compile()),
        None,
    )?;
    let start = Instant::now();
    let result = unit.with(|cx| {
        modules::compile_module(cx, source, path, root, context.lazy_compile(), context)
    })?;
    metric(3, start.elapsed().as_nanos() as u64);
    metric(0, 1);
    Ok(result)
}

#[derive(Clone)]
pub(crate) struct Deferred {
    body: preparse::Body,
    constructor: Option<Box<classes::Constructor>>,
    name: JsString,
    method: bool,
    strict: bool,
    variable: Scope,
    lexical: Scope,
    source: SourceText,
    path: SourcePath,
    interner: usize,
}

impl std::fmt::Debug for Deferred {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Deferred")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

impl Deferred {
    pub(crate) fn parsed_with(&self, interner: &Interner) -> bool {
        self.interner == interner.id()
    }
    pub(crate) fn compile(
        self,
        eager: bool,
        interner: &mut Interner,
        heap: &mut boa_heap::Heap,
    ) -> Result<HeapBox<CodeBlock>, &'static str> {
        let started = Instant::now();
        let (unit, node) = self.body.materialize(&self.source, self.strict, !eager)?;
        let result = unit.with(|cx| {
            if let Some(constructor) = self.constructor {
                return ByteCompiler::ox_compile_constructor(
                    cx,
                    node,
                    *constructor,
                    self.name,
                    self.variable,
                    self.lexical,
                    self.source,
                    self.path,
                    !eager,
                    interner,
                    heap,
                );
            }
            ByteCompiler::ox_compile_function(
                cx,
                node,
                self.name,
                self.method,
                self.strict,
                self.variable,
                self.lexical,
                self.source,
                self.path,
                !eager,
                interner,
                heap,
            )
        });
        metric(5, 1);
        metric(6, started.elapsed().as_nanos() as u64);
        Ok(result)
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
    fn ox_read(&mut self, name: &str, dst: &Register) {
        let name = self.ox_name(name);
        let binding = self.lexical_scope.get_identifier_reference(name);
        let index = self.get_binding(&binding);
        if !self.in_with
            && let Some(&reg) = self.const_binding_cache.get(&binding.locator())
        {
            self.bytecode.emit_move(dst.variable(), reg.into());
        } else {
            self.emit_binding_access(BindingAccessOpcode::GetName, &index, dst);
        }
    }
    #[allow(clippy::too_many_arguments)]
    fn ox_defer(
        &mut self,
        cx: &Cx<'_, '_>,
        node: NodeId,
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
        let params = match cx.semantic.nodes().kind(node) {
            AstKind::Function(f) => &f.params,
            AstKind::ArrowFunctionExpression(f) => &f.params,
            _ => cx.fail(span, "延迟编译目标必须是函数"),
        };
        let mut code = CodeBlock::new(name.clone(), length, strict);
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
        let source = self.source_text();
        code.source_info = SourceInfo::new(
            SourceMap::empty(self.source_path.clone()),
            name.clone(),
            SpannedSourceText::new(source.clone(), Some(cx.range(span))),
        );
        code.lazy = Some(Box::new(LazyCode::direct(Deferred {
            body: preparse::Body::capture(cx, node, span, method),
            constructor: None,
            name,
            method,
            strict,
            variable: self.variable_scope.clone(),
            lexical: self.lexical_scope.clone(),
            source,
            path: self.source_path.clone(),
            interner: self.interner.id(),
        })));
        metric(4, 1);
        let stub = HeapBox::new_in(code, self.heap);
        self.push_function_to_constants(stub)
    }
}
