//! 仅在隔离实验里把 Oxc 解析结果交给现有 Boa 编译器。
//! 任一节点无法表示时整个样本失败，不回退到原解析器。
mod access;
mod bindings;
mod classes;
mod expressions;
mod functions;
mod literals;
mod modules;
mod operators;
mod positions;
mod statements;

use b::expression::Identifier as Id;
use boa_ast as b;
use boa_interner::{Interner, Sym};
use oxc_ast::ast as o;
use oxc_span::{GetSpan, SourceType, Span as OS};
use std::time::Instant;

type L<T> = Result<T, String>;

struct Lower<'s> {
    source: &'s str,
    interner: &'s mut Interner,
    coords: positions::Coordinates,
    strict: bool,
    lazy: bool,
    identifier: u32,
    template: u32,
}

impl Lower<'_> {
    fn sym(&mut self, text: &str) -> Sym {
        self.interner.get_or_intern(text)
    }

    fn id(&mut self, text: &str, span: OS) -> Id {
        Id::new(self.sym(text), self.span(span))
    }

    fn pos(&self, byte: u32) -> b::Position {
        self.coords.pos(byte)
    }

    fn linear(&self, byte: u32) -> b::LinearPosition {
        self.coords.linear(byte)
    }

    fn span(&self, span: OS) -> b::Span {
        b::Span::new(self.pos(span.start), self.pos(span.end))
    }

    fn range(&self, span: OS) -> b::LinearSpan {
        b::LinearSpan::new(self.linear(span.start), self.linear(span.end))
    }

    fn error(&self, span: OS, message: &str) -> String {
        format!(
            "{} @ {} (byte {})",
            message,
            self.pos(span.start),
            span.start
        )
    }

    fn string(&mut self, literal: &o::StringLiteral<'_>) -> L<Sym> {
        self.cooked(literal.value.as_str(), literal.lone_surrogates)
    }

    fn cooked(&mut self, text: &str, lone_surrogates: bool) -> L<Sym> {
        if !lone_surrogates {
            return Ok(self.sym(text));
        }
        // Oxc 以 U+FFFD 和四位十六进制保存孤立代理项，包括原有的 U+FFFD。
        let mut units = Vec::with_capacity(text.len());
        let mut input = text;
        while let Some((prefix, rest)) = input.split_once('\u{fffd}') {
            units.extend(prefix.encode_utf16());
            let (hex, tail) = rest.split_at_checked(4).ok_or("代理项被截断")?;
            units.push(u16::from_str_radix(hex, 16).map_err(|_| "无效的代理项")?);
            input = tail;
        }
        units.extend(input.encode_utf16());
        Ok(self.interner.get_or_intern(units.as_slice()))
    }
}

fn lower<T>(
    source: &str,
    interner: &mut Interner,
    source_type: SourceType,
    strict: bool,
    lazy: bool,
    identifier: u32,
    build: impl FnOnce(&mut Lower<'_>, &o::Program<'_>) -> L<T>,
) -> L<T> {
    let started = Instant::now();
    let arena = oxc_allocator::Allocator::default();
    let parsed = oxc_parser::Parser::new(&arena, source, source_type).parse();
    if parsed.panicked || !parsed.diagnostics.is_empty() {
        return Err(format!("Oxc 解析失败 {:?}", parsed.diagnostics.first()));
    }
    let program = parsed.program;
    // 保留 Oxc 的早期错误检查，后端仍需要 Boa 的逃逸分析和作用域编号。
    let checked = oxc_semantic::SemanticBuilder::new_compiler().build(&program);
    if let Some(err) = checked.diagnostics.first() {
        return Err(format!("Oxc 语义检查失败 {err}"));
    }
    drop(checked);
    let parsed_at = started.elapsed();
    let mut lower = Lower {
        source,
        interner,
        coords: positions::Coordinates::new(source),
        strict: strict || program.has_use_strict_directive(),
        lazy,
        identifier,
        template: 0,
    };
    let ast = build(&mut lower, &program)?;
    let mut values = crate::FRONT_ADAPTED.get();
    values[0] += 1;
    values[1] += parsed_at.as_nanos() as u64;
    values[2] += (started.elapsed() - parsed_at).as_nanos() as u64;
    crate::FRONT_ADAPTED.set(values);
    Ok(ast)
}

pub(super) fn script(
    source: &str,
    interner: &mut Interner,
    strict: bool,
    lazy: bool,
    identifier: u32,
) -> L<b::Script> {
    lower(
        source,
        interner,
        SourceType::script(),
        strict,
        lazy,
        identifier,
        |cx, program| {
            let list = cx.list(
                &program.directives,
                &program.body,
                program.span.end,
                cx.strict,
            )?;
            Ok(b::Script::new(list))
        },
    )
}

pub(super) fn module(
    source: &str,
    interner: &mut Interner,
    _strict: bool,
    lazy: bool,
    identifier: u32,
) -> L<b::Module> {
    lower(
        source,
        interner,
        SourceType::mjs(),
        true,
        lazy,
        identifier,
        |cx, program| Ok(b::Module::new(cx.module_items(program)?)),
    )
}
